# Becoming the Operating System

The quickstart cheats. It starts Lima, Lima starts an Ubuntu VM that CI built with exactly the packages bun needs, and bun wakes up on a machine that was assembled for it. Then somebody reads the manual, finds five old mini PCs in a cupboard, and installs Reliaburger on real hardware. One box runs Debian, one runs whatever Ubuntu was current when it was last wiped, one has a hand-edited sysctl nobody remembers adding. The manual's prerequisites (Linux 5.8 or newer, cgroup v2, bpffs, rootful runc, eBPF) are now five separate questions with five separate answers.

Everything in this book so far has treated the operating system as somebody else's problem. This chapter makes it ours. We build an appliance image: Ubuntu 26.04 with bun as its only service, a read-only `/usr`, A/B update slots, and an installer that arrives over the network. Then we prove it works without owning a single physical test machine, which turned out to be half the work.

This was a spike, stages S1 to S4 of a six-stage plan, run in GitHub Actions and on one Mac over two days in late September 2026. The last stage, Dell Wyse 3040 thin clients on a real network, hasn't happened yet; the release gate runs it on three of them. So read this chapter as a report from the middle of the road. Most of the code here is shell, systemd units, mkosi configuration and iPXE script rather than Rust, and we'll explain each of those as it appears.

## Why remove the OS at all?

Look at what bun shells out to: `ip`, `nft`, `iptables`, `tc`, `ss`, `mount`, `mkfs.ext4`, `fallocate`, `btrfs` and `runc`. Every one of those is a version on somebody's disk. On a quickstart VM we control the versions. On a hand-built node we don't, and every hand-built node drifts into a snowflake: its own kernel, its own nft backend, its own unit-file edits.

An appliance collapses that. The image *is* the prerequisite list, tested together as one artefact, with one version per release across the whole fleet. Patching stops being the operator's job too: today Reliaburger upgrades only bun (Chapter 14's symlink swap), while the kernel and userland are left to whoever installed them. And by default there's no SSH, no shell and no package manager to harden, because the image has none of them. The `relish` API becomes the only way in.

"No SSH" is a promise, so a test keeps it. The lab profile adds `openssh-server` for debugging, and `image/tests/no_ssh_server.py` checks two places. The first is the mkosi configs, where an SSH server may appear only in a drop-in that matches `Profiles=lab`. The second is the manifest mkosi writes beside every built image, which lists what was really installed, dependencies included. A published build fails if that list has an SSH server in it. A lab build has to list `openssh-server`, because a check that has never seen an SSH server can't show it would notice one.

Some things an appliance doesn't fix. Firmware, BIOS boot order, flaky NICs and dead disks remain the operator's problem. You still back up `master.key`. And laptops keep the quickstart on Lima; the appliance is another delivery channel, not a replacement.

## Why not Talos, or Kairos?

Talos is the obvious prior art: an immutable, API-only Linux with A/B upgrades, and a hardened kernel that ticks every box bun needs. We looked hard. Its Kubernetes-less mode is experimental and controlplane-only, host-mode services were three weeks old, and running bun there would mean two management planes and two PKIs (`talosctl` beside `relish`). Its musl root filesystem lacks the iproute2 and util-linux bun calls. Its vendor had also announced its own non-Kubernetes container scheduling for December 2026. Not a poor technical fit any more, but a poor product fit for "the OS disappears and you only see Reliaburger". Talos is parked, to revisit in 2027.

Kairos came closer: build `FROM ubuntu:26.04`, let AuroraBoot serve it with a built-in ProxyDHCP, and get the installer and A/B images for free. But on Debian-family bases its package map installs `openssh-server`, `fail2ban`, `neovim`, `snmpd` and friends, which an 8 GB eMMC pays for in every image copy. It adds a second agent to every node, upstream's CI builds Ubuntu 26.04 but never boots it, and its partitioner can't format Btrfs, which bun prefers for volumes.

So we build our own with [mkosi](https://github.com/systemd/mkosi), systemd's image builder, on Ubuntu 26.04 LTS. Why Ubuntu rather than Debian 13, which Incus OS uses for the same design? Mostly runc. Ubuntu 26.04 ships runc 1.4.0 in main, while trixie carries the upstream-EOL 1.1 line, which Debian's own security tracker lists as still vulnerable to CVE-2025-31133. The quickstart guest is Ubuntu too, so both channels can share one package list, and 26.04's standard support runs to May 2031. We ride Canonical's generic kernel and never build or sign a kernel ourselves.

## One recipe, two architectures

The whole OS is one directory, `image/`, and its heart is `mkosi.conf`. It's INI-style: sections in brackets, `Key=value` lines, and a multi-line value continues on indented lines below its key.

```ini
[Distribution]
Distribution=ubuntu
Release=resolute
# universe carries systemd-repart, which mkosi's default initrd needs. …
Repositories=main,universe

[Output]
ImageId=reliaburger-os
OutputDirectory=mkosi.output
Format=disk
CompressOutput=zstd
# The UKI and the /usr partition images are what an A/B update writes, so
# keep them as separate files too.
SplitArtifacts=uki,partitions
ManifestFormat=json

[Content]
Bootable=yes
Bootloader=systemd-boot
UnifiedKernelImages=unsigned
UnifiedKernelImageFormat=%i_%v
…
RootPassword=hashed:!*
Packages=
        linux-image-generic
        linux-firmware-minimal
        linux-firmware-realtek
        systemd
        …
        libseccomp2
        uidmap
        btrfs-progs
        nftables
        iptables
        iproute2
```

`resolute` is 26.04's codename. `Format=disk` produces a whole partitioned disk image, and `SplitArtifacts=` also writes the pieces an update needs as separate files. The boot artefact is a UKI (Unified Kernel Image): the kernel, the initrd and the kernel command line glued into one EFI executable, which systemd-boot starts like any other EFI program. `%i_%v` names it `reliaburger-os_<version>.efi`, a name that matters later. The locked root password means there's no console login at all. The rest of the keyboard is shut too (#2279): a logind drop-in with `NAutoVTs=0` and `ReserveVT=0` leaves tty2 to tty6 without even a login prompt, a mask on `ctrl-alt-del.target` plus `CtrlAltDelBurstAction=none` makes Ctrl-Alt-Del do nothing (masking the target alone isn't enough, since seven quick presses make PID 1 force a reboot by itself; nor did the mask survive the first CI build, because `ctrl-alt-del.target` is `reboot.target`'s alias and systemd's own preset enables `reboot.target`, so `preset-all` swapped our mask for the alias, and our preset now disables it), and `kernel.sysrq = 176` keeps only SysRq's sync, read-only remount and reboot, the gentlest way to restart a hung node that has no login. None of it stops someone at the keyboard: physical access is still root. `image/tests/local_keyboard.py` checks all of it in each built image's `/usr` partition, settling every value the way systemd would across every file the image ships. It checks the other direction too: hardening is easy to overdo, so the script fails if the console unit is masked or no longer owns tty1's keyboard, or if the SysRq mask is tightened to 0, which would leave a hung node with no way back but the plug. When it rejects a mask it names each bit it found missing or extra, so `kernel.sysrq is 0` reads as "without 16 sync, 32 remount read-only, 128 reboot, Alt-SysRq-S, U, B can't restart a hung node". One thing `kernel.sysrq` never limits is root: the mask gates the keyboard and a serial break, and writing a letter to `/proc/sysrq-trigger` works whatever it says. That matters twice over, since the boot check's last-resort reboot is `echo b` to that file, and so are the Wyse lab's hard resets over SSH. The script's `config` mode, run on the repository, also insists the mask is in the image's `/etc`; only a built image may get away with having no `ctrl-alt-del.target` at all, because only there do we know systemd didn't ship the alias. The last six packages match the quickstart guest's list, `scripts/release/guest-images.json`, less its runc, which the image builds for itself ("A runc that couldn't wait", below), and Buildah included, so an appliance cluster can run `relish build` too. It didn't always ("A tour that couldn't build", below). From 0.3.0 the quickstart guest runs Ubuntu 26.04 too, so the two channels install the same packages from the same archive and test the same userland. mkosi can't read a JSON file, so rather than generate one list from the other we let a test hold them together: `test_guest_images.py` parses the `Packages=` block and fails if its tail and the guest's list drift apart.

The kernel package drags in the full `linux-firmware` set, hundreds of megabytes, unless something else provides it. `linux-firmware-minimal` does, and we add back only the Wyse's Realtek NIC firmware (and its Intel graphics firmware on x86-64, in `mkosi.conf.d/10-x86-64.conf`, a drop-in whose `[Match] Architecture=` line applies it to one architecture only).

The first green build still had a 226.6 MB UKI on x86_64. mkosi's default initrd carried far more kernel modules, with their firmware, than a machine needs to find its own disk. An explicit list fixed it:

```ini
KernelInitrdModules=
        /drivers/virtio/
        /drivers/block/virtio_blk
        …
        /drivers/nvme/host/
        /drivers/ata/ahci
        /drivers/mmc/
        /drivers/usb/storage/
        /drivers/md/dm-mod
        /drivers/md/dm-verity
        …
        /fs/btrfs/
        /fs/erofs/
        /fs/fat/
```

Virtio for VMs, NVMe and AHCI for mini PCs, MMC for the Wyse's eMMC, USB sticks, and the filesystems the image uses. The UKI dropped from 226.6 to 73.0 MB on x86_64 and from 213.4 to 58.6 MB on aarch64. On an ESP that has to hold two of them, that's the difference between fitting and not.

CI builds both architectures natively, x86_64 on `ubuntu-24.04` and aarch64 on `ubuntu-24.04-arm`, and neither needs root. mkosi builds in a user namespace and assembles the disk image with `systemd-repart` offline, without loop devices. The runner's own systemd is too old for the tools we need, so `ToolsTree=yes` has mkosi build its own pinned tools image first (1.6 to 1.7 GB, about a minute, and deliberately not cached to respect the repo's storage budget). Each run signs its `SHA256SUMS` with a throwaway Ed25519 key it generates on the spot. The real OS signing key comes after the spike, in its own protected environment.

Which pull requests pay for that build is a path list in `appliance.yml`, and the first list was too short. It named `image/`, `src/os/`, `src/appliance/` and `relish netboot`, but the image carries the PR's own bun and relish, and the boot test and the A/B fallback test exercise bun's start-up and its OS update API too. A change to `src/bun/api/os.rs` that reported an update healthy too early would have built no image at all ([#2484](https://github.com/reliaburger/reliaburger/issues/2484)). The second list added `src/bun/`, `relish os` and `relish image`, and was still too short, because it kept guessing which corners of the code the image exercises. Bun links nearly the whole crate: a change to the council's Raft log, the gossip layer, an eBPF program in `ebpf/` or `build.rs`, which compiles those programs and embeds the source bundle, can stop a node booting just as surely. So the list now names all of `src/`, `ebpf/` and `build.rs`, the release script the workflow's first job calls, and `Cargo.toml` and `Cargo.lock`, since the image's bun is built `--locked` from them. That's 60 to 90 minutes for nearly every code change, which is the honest price of the only tests that boot it.

Running a workflow isn't the same as requiring it. The merge queue requires one check, `ignored-test evidence`, and an hour and a half per queued group would stall it, so the appliance stays out of the queue. Instead the requirement sits where a whole train meets `main`: the gate PR. When that PR is ready for review and changes a file on the appliance's path list, which in practice every gate PR does, `select-jobs.sh` turns on a small `ci.yml` job that polls the GitHub API for `appliance.yml`'s run on the PR's head commit, and fails unless it passed. The final gate needs that job, so a red or missing appliance run turns the gate PR red. The path list lives in one place: [`appliance_gate.py`](../../scripts/ci/appliance_gate.py) reads it from `appliance.yml` itself, and translates GitHub's globs (`**` crosses directories, `*` doesn't) into a regex, so the two can't drift.

Paying 60 to 90 minutes on every code change turned out to be more than a train could afford. On 27 December 2026 each PR into `release-0-4-2` started its own appliance build, each holding a GitHub runner for over an hour, and the merge queue waited hours for runners those builds held. So the image moved. `pull_request` now fires only for PRs into `main`, which in practice means the gate PR, and a new `push` trigger on `release-*` builds the image once per train state, on the same path list (a test checks the two lists are equal, since `appliance_gate.py` reads only the first). The push runs share one concurrency group per train with `cancel-in-progress`, so a merge that lands while a build is going cancels it, and only the newest train state finishes:

```yaml
concurrency:
  group: ${{ github.event_name == 'pull_request' && format('appliance-pr-{0}', github.event.pull_request.number) || github.event_name == 'push' && format('appliance-train-{0}', github.ref_name) || format('appliance-run-{0}', github.run_id) }}
```

GitHub's expressions have no `if`/`else`, so `a && b || c` stands in for one, as it does in Python. Each event gets its own prefix, so a train push can't share a group with a pull request or with the Monday publish and cancel it. A break now shows up within one merge rather than on the PR that caused it, and the gate PR still waits for its own green run before the train reaches `main`.

The image's own Python tests are cheaper, and they used to run only in that workflow too. Now `make test-ci-scripts`, and so `make ci`, runs `image/tests` beside the other script tests. A few of them need Linux or a tool a Mac lacks (GNU `mv -T`, `/usr/lib/os-release`, `dnsmasq`), and each of those skips with a reason, so a Mac runs the rest and says what it left out.

"Pinned" is truer of mkosi than of its tools. On a Ubuntu runner the tools tree comes from Debian testing, which moves every day. On 18 November 2026 Debian's release team removed dnf5 from testing, and every appliance build failed with `Unable to locate package dnf5` before it reached our image. The dnf5 came from mkosi's `package-manager` profile, which adds dnf5, zypper and pacman so one tools tree can build Fedora, openSUSE or Arch images too. We build only Ubuntu, so `ToolsTreeProfiles=misc,runtime` leaves that profile out. From it we keep one package, `ubuntu-keyring`, which apt needs to check resolute's signed `Release` file, and `ToolsTreePackages=` names it. The general lesson: when a dependency you don't control can change under you, ask only for what you use, so less of it can break your build.

### The disk, partition by partition

Here's where the appliance stops looking like a normal Linux install. This is the layout of a freshly booted node on the 8 GiB disk CI used at the time:

```
vda1  512M vfat            esp                             /boot
vda2  1.1G erofs           reliaburger_2026.39.10          (/usr, verity)
vda3   64M DM_verity_hash  reliaburger_2026.39.10_verity
vda4  5.2G btrfs           reliaburger-data                /
vda5  1.1G                 _empty                          (slot B)
vda6   64M                 _empty                          (slot B verity)
```

A Wyse's "8 GB" eMMC is 8 × 10⁹ bytes, about 7.3 GiB, so on the real machine the data partition is about 1 GiB smaller. Four of those partitions come from the build, one `mkosi.repart/*.conf` file each. Two appear on first boot. Let's read the most interesting build-time one, slot A of `/usr`:

```ini
# Slot A of /usr: read-only EROFS checked by dm-verity. mkosi puts the verity
# root hash on the UKI's command line (usrhash=), so each UKI pins exactly
# its own /usr. …
[Partition]
Type=usr
Label=reliaburger_%A
Format=erofs
CopyFiles=/usr:/
Verity=data
VerityMatchKey=usr
# The partition UUID in the file name: sysupdate's @u gives slot B the same
# UUID, which is how the verity generator finds /usr from usrhash=.
SplitName=usr.%U
Minimize=best
SizeMinBytes=1100M
SizeMaxBytes=1100M
```

`Type=usr` is a GPT partition type, which lets systemd find the partition by what it is rather than by a `root=` argument. EROFS is a compact read-only filesystem. `Verity=data` with a matching `usr-verity` partition (`11-usr-verity.conf`) sets up dm-verity: a Merkle tree of hashes over every block, checked by the kernel as blocks are read, so a single flipped bit in `/usr` becomes a read error rather than silently different code. The label carries the image version (`%A`), which is how the update tool will tell slots apart. And the size is fixed at 1100 MiB on both ends, because an update must fit into either slot.

mkosi writes the root hash of that Merkle tree onto the UKI's command line as `usrhash=`. Think about what that means. The UKI now names the exact `/usr` it expects, down to every byte. Boot a UKI and the initrd finds the `usr` partition whose verity root matches, and nothing else will do. Kernel and userland become one versioned unit, which is exactly what an A/B update wants.

The fourth partition is the writable one:

```ini
[Partition]
Type=root
Label=reliaburger-data
Format=btrfs
CopyFiles=/:/
ExcludeFiles=/usr/
MakeDirectories=/usr /var/lib/reliaburger
Minimize=guess
GrowFileSystem=yes
```

It holds `/etc`, `/var` and bun's `/var/lib/reliaburger`, on Btrfs. Why does `/etc` live here, when the purist design ships a `/usr`-only image and builds `/etc` from nothing? Because Ubuntu keeps things in `/etc` that the system needs to work: linker paths, alternatives, certificates. A `/usr`-only image would boot with an empty `/etc`, and all of that would be missing. The cost is real, and we'll come back to it: a later image's `/etc` never reaches a node that's already installed.

The build keeps that partition as small as its contents (`Minimize=guess`), so the image downloads quickly. On first boot, `systemd-repart` runs in the initrd with a second set of definitions:

```ini
# mkosi.extra/usr/lib/repart.d/50-usr-b.conf
[Partition]
Type=usr
Label=_empty
SizeMinBytes=1100M
SizeMaxBytes=1100M
```

The first four files in that directory match the partitions that already exist, and `40-root.conf` there is just `Type=root`, which lets the data partition grow over the free space behind it. The last two append an empty slot B and its verity partition, labelled `_empty`, the label systemd-sysupdate looks for when it needs somewhere to write. In the CI run that proved it, repart grew the data partition from 109 MB to 5.2 GB and added both halves of slot B, and bun was healthy 11.6 s into the boot.

Getting there took one detour. With these definitions in the initrd's own tree, repart listed the four existing partitions, said "No changes", and did nothing, and we never found out why. Moving them into the image's `/usr/lib/repart.d` fixed it, because the initrd's repart also reads `/sysusr/usr/lib/repart.d`, which is slot A's `/usr` seen from the initrd.

The second detour took longer to see, because it only showed up now and then. Every so often a first boot reset itself 8.9 s in, before any of our units had printed a line. The CI steps that print the whole console said why: `[FAILED] Failed to start systemd-validatefs@sysroot.service`, then `Rebooting immediately`. systemd 258 added `systemd-validatefs`, which checks that the root filesystem sits in the GPT partition it was built for, and its unit carries `FailureAction=reboot-immediate`. On a first boot it starts at the same moment as repart, and nothing orders the two. Usually it reads the partition table before repart writes slot B into it. When it reads the table mid-write, it finds no GPT entry, and the machine resets. The next boot has nothing to repartition, so it goes through. On a fresh install that costs one reboot. In `hung-check.sh`, whose first boot is also a counted try, it spent one of the two tries before the check under test ever ran (#2626). The fix is a two-line drop-in in the default initrd, which mkosi builds with whatever `mkosi.initrd.conf/` adds: it orders `systemd-validatefs@sysroot.service` after `systemd-repart.service`. When repart has nothing to do, it finishes at once, so the wait costs nothing.

The finished image: 450.1 MB compressed for the whole x86_64 disk, 350.9 MB of that the `/usr` slot image, and a 76.5 MB UKI. A weekly update ships roughly the UKI plus `/usr`, about 430 MB on x86_64 or 380 MB on aarch64.

## Booting from a wire

Writing that image to a USB stick and walking it round five machines works. It's also the slowest, most hands-on step of the whole setup. Every mini PC we care about can boot from the network instead, so the installer should arrive that way.

The catch is the network. A home LAN already has a DHCP server, inside the router, and we can't ask people to reconfigure it. So we never hand out an address. We use ProxyDHCP: when a machine's firmware broadcasts its DHCPDISCOVER with `PXEClient` in option 60, the router answers with an address as usual, and our server answers the same broadcast with an offer that assigns nothing (`yiaddr` is 0.0.0.0) and only names a boot file. The firmware takes its address from one and its boot instructions from the other. Only PXE and HTTP Boot clients listen to proxy offers, so every other device on the LAN ignores us, and even a proxy left running by mistake can't break anyone's DHCP.

In the lab, dnsmasq plays both parts. The router config hands out addresses and nothing else, and the netboot server's config is the proxy:

```ini
port=0
dhcp-range=192.168.105.0,proxy,255.255.255.0
enable-tftp
tftp-root=/srv/tftp
dhcp-userclass=set:ipxe,iPXE
pxe-service=tag:!ipxe,ARM64_EFI,"Reliaburger iPXE arm64",ipxe-arm64.efi
pxe-service=tag:!ipxe,X86-64_EFI,"Reliaburger iPXE x86_64",ipxe-x86_64.efi
…
# iPXE itself (user class iPXE): hand it a script, never the iPXE binary again (no loop)
pxe-service=tag:ipxe,ARM64_EFI,"Reliaburger script",boot.ipxe
```

`port=0` turns off dnsmasq's DNS server, and the word `proxy` in the range is what makes it a proxy. The lab still runs it, but people installing a fleet shouldn't need dnsmasq, Python and a shell script: `relish netboot` does the same job in Rust, and we'll get to it after the iPXE scripts.

### PXE, then iPXE, then HTTP

Firmware PXE fetches its boot file over TFTP, whose 16-bit block numbers cap a file at about 32 MB with 512-byte blocks. Our installer UKI is 99 to 135 MB. So TFTP carries only [iPXE](https://ipxe.org), a small network boot program we build in CI from a pinned commit, and iPXE fetches everything else over HTTP.

iPXE runs scripts, and ours come in two layers. `embed.ipxe` is compiled into the iPXE binary, so it's the same everywhere. `boot.ipxe` sits on the netboot server and holds anything site-specific, so one binary serves every site. iPXE's script language is small: `:label` and `goto` for control flow, `${name}` for settings, and `a || b` to run `b` if `a` fails. A failed command without `||` ends the script, which is why you'll see `|| echo -n` used as "ignore that". Here's the embedded script's core:

```
set tries:int32 0
set waits:int32 0
:retry
dhcp || goto wait
isset ${proxydhcp/next-server} || goto noproxy
set server ${proxydhcp/next-server}
goto chain
:noproxy
# The ProxyDHCP answer races the LAN's DHCP offer, and iPXE only waits for
# it when that offer says PXEClient, which a home router's doesn't. Ask
# again twice before settling for next-server.
inc tries
iseq ${tries} 3 || goto retry
set server ${next-server}
:chain
set tries:int32 0
echo reliaburger: iPXE ${buildarch} at ${ip}, boot server ${server}
chain --autofree tftp://${server}/boot.ipxe || goto failed
:failed
# Told to boot the next option: go now, not after the retries below, which
# are for a server that hasn't answered.
isset ${reliaburger-next} && goto next || echo -n
:wait
# Give up after about 30 s, so a machine whose boot order puts the network
# first still reaches its disk when no netboot server is around.
inc waits
iseq ${waits} 6 && goto give_up || echo -n
…
:give_up
echo reliaburger: no netboot server answered; trying the next boot option
exit 1
:next
exit 1
```

It prefers the proxy's server, falls back to plain `next-server` (which is what QEMU's built-in network provides in CI), and gives up after six waits so the firmware moves on to the disk. The race comment and `--autofree` are both scars, and we'll get to them in the lessons.

`boot.ipxe` then chains the installer, passing it a command line:

```
set base http://${server}:8080/${buildarch}
echo reliaburger: chaining ${base}/installer.efi
chain --autofree ${base}/installer.efi reliaburger.url=${base} console=tty0 console=${console},115200
```

Arguments given to a UKI replace its built-in command line (with Secure Boot off, which it is on the Wyse fleet), which is why this line repeats the console settings. `reliaburger.url=` tells the installer where the image lives.

Two `console=` arguments don't make two equal consoles. The kernel prints its own messages to both, but `/dev/console`, where a service's `StandardOutput=console` goes, is the last one named: the serial port. Every CI test reads that port, so it stays last. A Wyse 3040 has no serial port, though, and its monitor would show the kernel booting and then nothing while the installer worked. So the installer's `say` writes each line twice, once to its output and once to `/dev/tty1`, the screen:

```bash
screen=${RELIABURGER_SCREEN:-/dev/tty1}
say() { echo "reliaburger-install: $*"; echo "reliaburger-install: $*" 2>/dev/null >>"$screen" || true; }
```

Bash applies redirections left to right, so `2>/dev/null` is already in place when `>>"$screen"` fails on a machine with no screen, and the error message goes nowhere; `|| true` keeps `set -e` from ending the install over it. `ask-to-wipe` carries the same two lines, and a test checks that the two scripts still match.

### `relish netboot`: three servers and one rule

`relish netboot os` replaces dnsmasq, Python's `http.server` and the script gluing them together. It's three small servers in `src/relish/netboot/`: a ProxyDHCP on UDP 67 and 4011, a read-only TFTP server on UDP 69, and HTTP through axum on 8080. They share one rule: **nothing is served until it's checked.** At start-up, `artefacts::load` verifies each architecture's `SHA256SUMS` signature against the release keys, then hashes every file it lists, and refuses to start if anything is off. A netboot server that hands out an unverified file installs it on every machine that asks, so a refusal is the friendly outcome.

Each server is a pure function wrapped in a thin loop. The ProxyDHCP's whole policy is one function:

```rust
pub fn answer(
    request: &Message,
    port: ListenPort,
    context: &DhcpContext,
) -> Result<Answer, Ignored> {
    let mac = client_mac(request).ok_or(Ignored::NotEthernetRequest)?;
    let http_client = match class_identifier(request) {
        Some(class) if class.starts_with(b"PXEClient") => false,
        Some(class) if class.starts_with(b"HTTPClient") => true,
        _ => return Err(Ignored::NotPxe),
    };
    …
}
```

`Message` is a parsed DHCP packet from the `dhcproto` crate, and `Result<Answer, Ignored>` says the function either answers or explains why not. `Ignored` is an enum, so "a laptop asking for an address" (`NotPxe`, silent) and "a BIOS machine we can't boot" (`UnsupportedArch`, logged) are different values, and the compiler makes the log code handle each. `b"PXEClient"` is a byte-string literal, a `&[u8; 9]` rather than a `&str`, because DHCP options are bytes, not text. The `?` after `ok_or` turns a missing MAC into an early `return Err(…)`, the same trick `?` plays on any `Result`.

Because `answer` touches no sockets, the tests feed it hand-built packets: a UEFI DISCOVER (architecture 7) must get `ipxe-x86_64.efi`, arm64 (11) `ipxe-arm64.efi`, HTTP Boot (16, 19) an `http://` URL and `HTTPClient`, and iPXE (user class `iPXE`) `boot.ipxe`. Firmware never gets option 43 and iPXE does, for a reason the Wyse taught us ("The Wyse's first night", below). One test replays the exact request the Wyse sent, byte for byte. A Raspberry Pi's own network bootloader says architecture 0, which reads as BIOS, so `answer` spots it by its vendor class or its MAC prefix and logs that Pis aren't supported yet (#1971), rather than calling it BIOS. Two property tests, with `proptest`, throw thousands of random requests at it and check what must never happen: a reply with a non-zero `yiaddr`, or any reply at all to a client that didn't say `PXEClient` or `HTTPClient`. Those two properties are why a ProxyDHCP can't hurt a LAN, so they're worth more than any number of examples.

One more line deserves a look. `dhcproto` has a few `debug_assert!`s on option lengths, which a crafted packet can trip in a debug build. A panic in the DHCP task would quietly take the server down, so decoding runs inside `std::panic::catch_unwind`, which turns a panic into an `Err` we treat as "not DHCP". It's not something you reach for often in Rust: panics are for bugs, not input. Here the bug is in someone else's parser, and our input comes from anyone on the LAN.

TFTP is RFC 1350 plus option negotiation: `blksize` (we cap it at 1468, so a block fits one Ethernet frame), `tsize` and `timeout`. The sender is a state machine, `Transfer`, with `on_packet` and `on_timeout` returning a `Step`: send this, wait, done, or give up. It only resends on a timeout, never on a duplicate ACK. Resending on both is the Sorcerer's Apprentice bug, where every late ACK doubles the traffic from then on. UEFI firmware also has a habit worth knowing: it asks for a file with only `tsize`, reads the size from our option acknowledgement, and sends an error to stop. That's a size probe, not a failure, so it isn't logged as one.

The last piece fixes something dnsmasq couldn't. A machine whose boot order puts the network first used to install itself again on every boot. Now the TFTP `boot.ipxe` is just a hand-over:

```
chain --autofree http://192.168.1.20:8080/boot.ipxe?mac=${netX/mac}&uuid=${uuid}&arch=${buildarch} || exit 1
```

The HTTP handler reads the MAC and SMBIOS UUID from the query and answers with the install script, or with `exit 1` if that machine installed before. It remembers machines in a small JSON file next to the artefacts. At first it did that once the whole installer had streamed out, so a download that died halfway didn't count; the review of the 0.3.0 train pointed out that a finished download isn't a finished install. A machine whose disk write failed was then recorded, sent to a blank disk on its next boot, and stuck there. So now each install script carries a random *install ticket*, and the installer, once the image is written, hashed and given a boot entry, posts it back to `/installed`. Only that report records the machine. The disk report carries the same ticket, so relish believes either report only from the machine it sent the script to. And the installer UKI itself is sent from memory, from the very bytes that were hashed at start-up, since it's the program that checks everything after it. `exit 1` rather than `exit`: UEFI firmware may stop at its boot menu when a boot option returns success, but it moves on to the next one, the disk, after a failure.

That `exit 1` didn't do what we thought, though, and the 0.3.5 Wyse lab showed it (#2603). With the network first in the boot order, an installed Wyse asked relish, got "installed already, booting the next option", printed `Could not boot: Error 0x00000001` twice, then `no boot script yet, retrying in 5 s`, and asked again. Six times, for a minute and a half, before the firmware moved on. In iPXE, `exit` ends the script it's in, not iPXE. Reading `exit_exec` in iPXE's `core/exec.c` shows why: it sets the shell's stop state to "end this command sequence", and the script loop consumes that state as it returns. So the HTTP script's `exit 1` failed the `chain` in the TFTP `boot.ipxe`, whose `|| exit 1` failed the `chain` in `embed.ipxe`, and that one's `|| goto wait` is the path for a server that hasn't answered yet. An exit status can't say "I did answer: go away"; it's the same 1 either way. iPXE settings can, because they're global: a setting one script sets, the next one up reads. So the "boot the next option" scripts now `set reliaburger-next 1` before their `exit 1`, and `embed.ipxe` checks it after a failed chain, before it waits, and exits to the firmware at once. Firmware with iPXE built in, which runs relish's TFTP `boot.ipxe` without our embedded script, still gets the `exit 1` it always did. A unit test holds the two sides together: the scripts relish serves must end with that `set` and `exit 1`, and `embed.ipxe`, read with `include_str!`, must check the same setting between its failed chain and `:wait`. To see it on real iPXE, we built v2.0.0's `ipxe.efi` for arm64 with the old and new `embed.ipxe` and booted each in QEMU, from a FAT disk first in the boot order (QEMU's arm64 firmware has no network boot of its own), with an installed disk second, relish's TFTP script, and its "installed already" answer over HTTP. The old one asked six times and booted the disk after five retries; the new one asked once and booted the disk 20 s after power-on. CI's netboot reinstall test, which boots network first, now fails if iPXE retries after being told the machine installed.

The ticket promised more than it delivered, though. The 0.3.3 audit noticed that it came from `GET /boot.ipxe?mac=<mac>`, which anyone could ask for, naming any MAC: `curl` it with a Wyse's MAC, read the ticket out of the script, post `/installed`, and that Wyse is recorded as installed without ever installing. So now the ticket goes only to the address the machine's own DHCP request came from. The DHCP servers already pair each address with a MAC for the boot logs ([Watching a boot you can't see](#watching-a-boot-you-cant-see)), so the HTTP handler asks them, and it learns the request's address with axum's `ConnectInfo<SocketAddr>` extractor. That one needs the server to record each connection's peer, which is why `relish netboot` serves `router(state).into_make_service_with_connect_info::<SocketAddr>()` rather than the plain router. A machine also holds one ticket at a time, so asking for 256 of them no longer blocks every other install for an hour. The first version of this took "its DHCP request" to mean the request's source address, and CI's reinstall test caught the gap. The firmware asks relish on UDP 4011 from the address the LAN's server gave it, but iPXE then runs DHCP again, takes its boot file from relish's proxy offer and its address from the LAN's server, and needn't get the same one: the firmware asked from `10.42.0.111`, iPXE fetched `boot.ipxe` from `10.42.0.110`, got no ticket, and the installer couldn't ask whether to wipe the disk. iPXE's request for its address is a broadcast DHCPREQUEST naming that address in option 50, so relish hears it even though it's for the other server, and `dhcp::requested_address` pulls the MAC and address out of it. It counts only for a MAC relish answered, which `Peers::requested` checks. Is it airtight? No. DHCP has no authentication either, and a host that forges a DHCP request with the Wyse's MAC still gets its ticket. What it buys is honesty: the design doc says the install LAN is trusted, and the code no longer claims more.

The safety rails are small. `--mac` limits who gets answered, `--for` (an hour by default) stops a forgotten server, and before binding anything it broadcasts a PXE DISCOVER of its own and listens for five seconds. It was two until the netboot demo's router, a dnsmasq, answered after three: dnsmasq pings an address before it offers it, to be sure nobody holds it, and so do many home routers that run dnsmasq underneath. Another boot server answering stops the start, because two ProxyDHCPs race for every machine. The router answering is what we want. Nothing answering gets a warning but no refusal: "nothing hands out addresses on en7". A ProxyDHCP with no DHCP server beside it boots nothing, and the most likely reason in the lab is a switch that isn't plugged into the router, or a cable in the wrong port.

The listening loop reads well once you know two small idioms:

```rust
let mut address_servers: Vec<AddressServer> = Vec::new();
let deadline = tokio::time::Instant::now() + wait;
while let Ok(received) = tokio::time::timeout_at(deadline, socket.recv_from(&mut buffer)).await
{
    let (len, source) = received?;
    …
    if let Some(server) = dhcp::competing_server(&reply, xid, *source.ip())
        && server != own
    {
        return Ok(Network::BootServer(server));
    }
    if let Some(address) = dhcp::address_server(&reply, xid, *source.ip())
        && !address_servers.iter().any(|s| s.address == address)
    {
        address_servers.push(AddressServer {
            address,
            pxe_client: dhcp::says_pxe_client(&reply),
        });
    }
}
```

`timeout_at` wraps a future and returns `Err(Elapsed)` if the deadline passes first, so `while let Ok(…)` keeps reading until time's up, and the deadline is fixed once rather than restarted by every packet. Afterwards an empty list means `Network::Silent`, and anything else is `Network::AddressServers(address_servers)`. The probe takes its socket and its target as arguments, so the tests run it on loopback against a fake router, a fake competitor and silence, without root or a LAN.

The first version kept only the first DHCP server it heard, which was all a ProxyDHCP beside a router needs: `address_server.get_or_insert(server)` in the loop, then `address_server.map_or(Network::Silent, Network::AddressServer)`. That last call shows a small Rust trick. A tuple variant like `Network::AddressServer` *is* a function from its field to the enum, so it can go where a closure would, in place of `|s| Network::AddressServer(s)`. The list came later, with the isolated lab below, which needs to know every DHCP server on the wire and whether each one said `PXEClient`.

Making it work on a Mac taught us two things about BSD sockets. The probe listens on UDP 68, the DHCP client port, which the machine's own DHCP client may hold. On macOS, `configd` didn't hold it at all on our M2 while idle, but it may open it to renew a lease. Linux's `SO_REUSEADDR` lets two UDP sockets share a port loosely; BSD's doesn't, and the flag that does is `SO_REUSEPORT`, which both sockets must set. When they do, a broadcast goes to both, so the probe gets its copy of the router's offer without stealing it from anyone. The probe sets both flags. The servers' own sockets on 67, 69 and 4011 set neither: two netboot servers sharing port 67 would split the requests between them instead of the second one failing to start, which is the race we refuse elsewhere. They used to set `SO_REUSEADDR` out of habit, which is harmless on a Mac. CI caught it on the first Linux run: there, two sockets that both set it share the port, and a test that expected the second bind to fail watched it succeed. UDP has no `TIME_WAIT`, so the flag was buying nothing anyway.

Sharing only works with a client that also sets `SO_REUSEPORT`. Many Linux DHCP clients hold port 68 alone, and then the probe can't listen at all. We had to choose between refusing to start and starting with a warning. Refusing sounds safer, but it would stop netboot on an ordinary Linux laptop, and the only fix would be to stop the laptop's DHCP client, which is worse than the risk the check guards against. So `when_the_probe_cannot_run` turns any failure except a missing root into a warning that says what wasn't checked, and two unit tests pin that choice down.

### A lab with no router

All of this assumes a router: something on the LAN that hands out addresses, for as long as the cluster lives. The lab first planned a Raspberry Pi for that job, on a switch isolated from the home network. On 8 October 2026 we dropped the Pi and asked whether the Mac running `relish netboot` could be the router too, with dnsmasq for DHCP.

The obvious version fails at once. dnsmasq needs UDP 67, relish's ProxyDHCP needs UDP 67, and relish's server socket is exclusive on purpose. We could have let the two share it: on BSD both sockets set `SO_REUSEPORT` and each gets a copy of every broadcast. But that's exactly the loose sharing we'd just removed, because it lets two netboot servers run side by side without either noticing.

The PXE specification has a better answer, in section 2.2.4. A DHCP server can put option 60, the vendor class, in its offer, set to `PXEClient`. To PXE firmware that means "I gave you an address but no boot file; ask me for the boot part on UDP 4011". And 4011 is the port relish already answers for firmware that sends its ProxyDHCP a direct request. So dnsmasq keeps 67, and relish answers on 4011 alone. Neither shares a port, and relish needed only two changes: one flag, `--mode-dhcp-proxy`, and a different reading of the probe.

dnsmasq's side is two lines in `image/lab/mac/dnsmasq.conf`:

```
dhcp-vendorclass=set:pxe,PXEClient
dhcp-option-force=tag:pxe,60,PXEClient
```

The first tags any client whose own vendor class contains `PXEClient`: the firmware, and iPXE after it. The second sends option 60 to those clients only, so an installed node renewing its lease gets an ordinary offer. pf on the Mac takes the lab's traffic out through the Wi-Fi. It loads into an anchor under `com.apple`, because macOS's own `/etc/pf.conf` already has a `nat-anchor "com.apple/*"`, and the lab's rule can then be flushed without touching the system's.

On the Rust side, the flag becomes an enum, not a `bool` that travels through the code:

```rust
pub enum DhcpSetup {
    Router,
    ThisMachine,
}
```

and `run` skips the port-67 socket for `ThisMachine`. The servers run under one `tokio::select!`, which finishes when any of its branches does, so a missing server still needs a branch that never finishes:

```rust
let dhcp_task = async move {
    match dhcp_socket {
        Some(socket) => dhcp_loop(socket, ListenPort::Dhcp, dhcp_context, dhcp_log).await,
        None => std::future::pending().await,
    }
};
```

`std::future::pending()` is a future that never completes. Both arms of the `match` must have the same type, and `pending()` takes whatever type it's asked for (here `std::io::Result<()>`), so the branch type-checks and `select!` never picks it. `async move` makes the block own the socket and its own clones of the context and the log, so the original `context` can still go to the 4011 server on the next line.

The probe's reading changes with the setup. Beside a router, any DHCP server is welcome. Beside our own dnsmasq, a DHCP server at any *other* address is a refusal: machines that take its offer never learn about port 4011, and two DHCP servers on one switch is a fault in its own right. An offer from our own address without `PXEClient` gets a warning that names the two dnsmasq lines. And silence is ambiguous, because a server on the same machine doesn't always hear its own broadcasts. So the probe asks the kernel instead: it tries to bind UDP 67 with the same exclusive socket the servers use. If the bind fails with "address in use", something here is serving DHCP. If it succeeds, nothing is, and relish says to start dnsmasq first.

CI runs both setups on every lab build. `relish-netboot-install.sh` takes a mode. In `router` mode it runs the router in a network namespace, as before. In `dhcp-proxy` mode it runs the lab Mac's own `dnsmasq.conf` on the runner, with the bridge and subnet swapped in, and starts relish with `--mode-dhcp-proxy`. A VM installs from them, and the test checks relish's log for an `ack on 4011` to the firmware, another to iPXE, and no `offer` from port 67. OVMF follows section 2.2.4, and so does the Wyse 3040: on its first night in the lab it took dnsmasq's address and asked relish on 4011. What it did with relish's answer is the next story. That run also moved this test's VM from a virtio NIC to QEMU's Intel `e1000e`, so the installer has to drive the NIC most mini PCs carry.

The second thing: since Mojave, macOS lets any user bind a port below 1024 on `0.0.0.0`, but not on a specific address. So DHCP binds without sudo on a Mac, and TFTP, which listens on the interface's own address, is what asks for root.

Two smaller fixes came from the Mac lab plan. An interface whose DHCP never answered gets a self-assigned `169.254.x.x` address from macOS, and relish used to serve from it, telling machines to fetch iPXE from an address they can't reach. `interface::pick` now refuses one and says what to check. And TFTP can hand out either of the two iPXE builds CI makes: `snp`, the default, or `full` with `--ipxe full`, for a machine whose firmware network stack misbehaves. Both are hashed and held in memory at start-up like the SNP build always was, so the choice is just which bytes go under the name DHCP gave out.

What `relish netboot` serves comes from `relish image download`, and that command first guessed the wrong architecture. Its `--arch` defaulted to `std::env::consts::ARCH`, the architecture relish itself was compiled for. On the maintainer's lab, an M2 MacBook serving ten x86_64 Wyses, that's `aarch64`: the download worked, the signatures checked out, and not one Wyse could have booted what it saved. The laptop that serves the files is rarely the architecture of the machines that run them. So the download now fetches every architecture the release offers, and `--arch` narrows it:

```rust
/// Only this architecture, x86_64 or aarch64 (repeat for more; default: every one the release has).
#[arg(long = "arch", value_name = "ARCH", value_parser = reliaburger::relish::image::parse_arch)]
arches: Vec<reliaburger::relish::netboot::Arch>,
```

A `Vec` field makes clap accept the flag any number of times, `--arch x86_64 --arch aarch64`, the same repeatable style as `relish netboot --mac`. With no `--arch` the vector is empty, and empty means "everything". `value_parser` runs `parse_arch` on each value as clap reads it, so `--arch riscv64` fails before relish touches the network, and the field holds `Arch`, the enum `relish netboot` already uses, not strings. The choice itself is a pure function, `select_architectures`, that takes what the channel offers and what the operator asked for: the tests check the default, a narrowed list, and a request for an architecture the release doesn't have. The last line names what landed, `Saved x86_64 and aarch64 under os (os/x86_64/, os/aarch64/)`, so nobody has to `ls` to find out. It costs one more image's download, a few hundred megabytes, which is cheap next to a lab of machines that won't boot.

Those tests stop at the choice, and the loop that does the fetching went untested for a while. It runs the channel, its signature, each architecture's signed `SHA256SUMS`, then every file, streamed to a `.part` file and renamed into place. Now a test builds a release the way GitHub lays one out, signs it with a key it makes on the spot, and serves it from a small axum router on loopback. The router has no routes, only a `fallback` that reads whatever path it's asked for from a temporary directory. The tests check five things:

- the files an install needs land where `relish netboot` looks, and the update parts don't come down;
- a second run fetches nothing, because each checked copy is reused;
- a copy changed on disk is fetched again;
- a file swapped on the server after its sums were signed is refused and deleted, with no `.part` left behind;
- a channel signed by another key leaves the directory empty.

A review then found the download could wait for ever. The client had no timeouts at all, so a server that accepted the connection and went quiet hung `relish image download` until someone pressed Ctrl-C. The obvious fix, a limit on the whole request, is the wrong one here. An image is hundreds of megabytes, and on a slow link a healthy download can take an hour. What we want to catch is silence, not slowness. So `download_client` gives reqwest a `connect_timeout` (30 seconds) and a `read_timeout` (60 seconds). The second one is per read: it starts again with every chunk that arrives, so it fires only when the server stops sending. When either fires, the error says which: `timed out connecting to the server`, or `timed out waiting for the server to send more`. `relish os list` and `relish os upgrade` read the channel through the same client.

The tests pass both timeouts in as arguments, so they can use 200 milliseconds instead of a minute. Their server is a bare `TcpListener`. It reads the request, then either says nothing or sends headers promising a megabyte and a few bytes of it, and holds the socket open. Each test wraps the download in a 10-second `tokio::time::timeout` of its own, so a regression fails the test instead of hanging the suite. Before the fix, both did exactly that. The first version of the server answered as soon as it accepted, before it had read the request, and that failed now and then for an unrelated reason: hyper drops a connection that sends bytes before it has asked for anything. A server that only pretends to be HTTP still has to take its turn.

### The installer: curl | zstd | dd

The installer is its own mkosi subimage, `image/mkosi.images/installer/`, with `Format=uki`. Its initrd *is* the whole installer: a small Ubuntu with networking, curl, zstd, openssl, the partition tools and `efibootmgr`, running from RAM. One systemd unit starts `/usr/lib/reliaburger/install` once the network is up.

"Once the network is up" hides a list. The installer carries only the kernel modules its `KernelModules=` names: virtio, NVMe, AHCI, MMC, USB, and the wired NICs of the machines we target. Those are Realtek's RTL8111 and RTL8125, Intel's I219 (`e1000e`), I225 and I226 (`igc`), `igb`, and `e1000` for QEMU, Broadcom's `tg3`, and USB adapters. mkosi adds each module's hard dependencies, the ones the kernel's linker records, but not its soft ones. A soft dependency is a module that should be loaded first, without the code calling it directly. That gap cost the Wyse its network ("A driver that needs a driver", below), so CI now opens every built installer and checks it (`image/tests/installer_modules.py`).

The Wyse has 2 GB of RAM, and a netbooted installer runs from that RAM. If it downloaded a half-gigabyte image into tmpfs before writing it, it would be fighting the kernel for memory. So the installer never holds the image. First it fetches `SHA256SUMS` and its signature, checks them against the Ed25519 public key built into the installer, and pulls out the one hash it expects. Then it streams:

```bash
# Hash the compressed stream as it passes; dd writes with O_DIRECT so the
# page cache doesn't fill with the image either.
fifo=/run/image.fifo
rm -f "$fifo"
mkfifo "$fifo"
sha256sum <"$fifo" | cut -d' ' -f1 >/run/image.sha256 &
hasher=$!
…
curl -fsS --retry 5 --retry-connrefused "$url/$image" \
    | tee "$fifo" \
    | zstd -dc \
    | dd of="$disk" bs=4M iflag=fullblock oflag=direct conv=fsync status=none \
    || { wipefs -a -q "$disk" || true; fail "writing $image failed"; }
wait "$hasher"
…
actual=$(cat /run/image.sha256)
if [ "$actual" != "$expected" ]; then
    wipefs -a -q "$disk" || true
    fail "$image hashed to $actual, not $expected; wiped $disk"
fi
```

If you write more Python or Go than shell, a few pieces need unpacking. `mkfifo` creates a named pipe, a file-shaped channel with no storage behind it. `sha256sum` reads from it in the background (`&`), and `$!` remembers that background job's process ID. `tee` copies the compressed download into the pipe while also passing it along to `zstd -dc`, which decompresses to standard output, which `dd` writes to the disk. `iflag=fullblock` makes `dd` wait for full 4 MiB blocks from the pipe, `oflag=direct` bypasses the page cache, and `conv=fsync` flushes before exiting. So the bytes are hashed, decompressed and on disk in one pass, and the image never exists anywhere as a whole file.

Notice what that costs us: we only learn whether the image was genuine *after* writing it. The answer is to treat the disk as untrusted until the hash matches, and to wipe it if it doesn't. A half-written or tampered disk never gets a boot entry.

Did it really stay out of RAM? The script samples its own cgroup's `memory.stat` every half second while streaming. In CI, on x86_64 with 2 GiB, it used at most 20 MiB of anonymous memory. Its cgroup peaked at 780 MiB, but the rest of that was page cache the kernel can drop, and `MemAvailable` never fell below 1368 MiB. The install took 14 s from netboot, and the installed system reported `bun healthy` 8.7 s into its first boot.

Which disk? The largest fixed, writable one:

```bash
disk=$(lsblk -dnbpo NAME,TYPE,RM,RO,SIZE \
    | awk '$2 == "disk" && $3 == 0 && $4 == 0 && $1 !~ /\/(zram|loop|ram)/ { print $5, $1 }' \
    | sort -n | tail -n 1 | cut -d' ' -f2)
```

Not removable (`RM` is 0), not read-only (`RO` is 0), which also rules out the Wyse's eMMC boot partitions, since Linux exposes those read-only.

### Going back to the disk

After a successful write, two more things happen. `sgdisk -e` moves the backup GPT header to the real end of the disk (CI built the image for a smaller one), so first boot's repart can grow into the space. And the installer puts a firmware boot entry for the disk at the front of `BootOrder`:

```bash
efibootmgr -q -c -d "$disk" -p 1 -L "Reliaburger OS" -l "$loader" || return 1
new=$(efibootmgr | sed -n 's/^Boot\([0-9A-F]\{4\}\)\*\{0,1\} Reliaburger OS.*/\1/p' | head -n 1)
order=$(efibootmgr | sed -n 's/^BootOrder: //p' | tr ',' '\n' | grep -vx "$new" | paste -sd, -)
efibootmgr -q -o "$new${order:+,$order}"
```

Why bother, when the operator can set the boot order in the BIOS? Because you put network boot first to install, and then you forget. A machine that network-boots every time would reinstall itself every time, or stall waiting for a server that's gone home. So the installer makes the disk come first. And if a machine does network-boot onto a disk that already carries a `reliaburger-data` partition, the installer leaves the disk alone: it puts the disk's boot entry first again, also names it as the next boot with `efibootmgr -n`, and reboots into the existing install. Wiping any other non-empty disk needs `reliaburger.wipe=1` on the command line, or a yes from the operator, which is the next section. The removable-media path, `\EFI\BOOT\BOOT*.EFI`, stays as a fallback for firmware that forgets entries the OS created.

### Asking before wiping

Ten second-hand Dell Wyse 3040s arrived for the lab. Some had blank eMMCs. Some still had ThinOS on them. The installer above refuses a disk that isn't empty unless the kernel command line says `reliaburger.wipe=1`, and `relish netboot` writes that command line, so the obvious fix is a `--wipe` flag that adds it. It's also the wrong fix. A flag that wipes every machine that network-boots will one day meet a laptop on the same switch whose owner pressed F12 at the wrong moment.

So the decision moved to the person at the `relish netboot` terminal. Before it writes anything, the installer runs `ask-to-wipe`, which posts what `lsblk -P` sees on the disk to the URL `relish netboot` gave it on the command line (`reliaburger.ask=http://…/disk?mac=…&uuid=…`). It gets back a ticket, and polls `GET /disk/<ticket>` every two seconds. Meanwhile the operator sees:

```
21:04:17 relish netboot: 6c:4b:90:12:34:56: /dev/mmcblk0, 7.8 GB, gpt, 4 partitions: vfat "EFI", ext4 "ThinOS", (no filesystem), swap — wipe? [y/N]
```

The whole policy is one pure function in `src/relish/netboot/wipe.rs`:

```rust
pub fn decide(
    report: &DiskReport,
    mac: Option<MacAddress>,
    pre_approved: &[MacAddress],
    answer: Answer,
) -> WipeDecision {
    without_asking(report, mac, pre_approved).unwrap_or(match answer {
        Answer::Yes => WipeDecision::WipeAndInstall,
        Answer::No | Answer::NoAnswer | Answer::NoTerminal => WipeDecision::Decline,
    })
}
```

`without_asking` returns `Some(Install)` for a blank disk, `Some(WipeAndInstall)` for a MAC that `--wipe` lists, and `None` for everything else, which is when the operator's answer counts. `unwrap_or` takes the `Option`'s value if there is one, or the fallback. The `match` lists every `Answer` variant, so adding a fifth one later (say, "wipe all remaining") won't compile until someone decides what it means here. That's the decision table, and the unit test walks it row by row:

| Disk | `--wipe` lists it | Operator | Result |
|------|-------------------|----------|--------|
| blank | either | not asked | install |
| used | yes | not asked | wipe, install |
| used | no | `y` | wipe, install |
| used | no | anything else | leave it alone |
| used | no | no answer in 10 minutes | leave it alone |
| used | no | no terminal (stdin isn't a TTY) | leave it alone |
| a node's | either | `y` | wipe, install |
| a node's | either | anything else, no answer or no terminal | leave it alone |

A disk that already holds Reliaburger OS never reaches the table: as before, the installer boots it. Unless the operator asked for a reinstall. Then the installer would boot the old system, because nothing told it otherwise, and `--reinstall` used to stop there. Now the install script adds `reliaburger.reinstall=1` to the command line, and the installer's "already installed" check steps aside, so the disk reaches the table as a used one: a yes or `--wipe`, never a silent wipe.

That opened a loop. A machine whose firmware tries the network first, as CI's reinstall test sets up on purpose, would ask relish on every boot, and `--reinstall` would install it every time. So `HttpState` keeps the machines that installed during this run, and `--reinstall` applies to each machine once:

```rust
let this_run = state
    .reinstalled
    .lock()
    .await
    .iter()
    .any(|machine| machine.same_machine(&client));
```

A machine in that list is treated as if `--reinstall` were off, so the record sends it to its disk.

`same_machine` is the rule the declined list already used: the same MAC or the same UUID, and two machines that say nothing about themselves are never the same. It now lives on `BootClient`, and the declined list and the reinstall list both call it.

The log lines lagged behind, and the Wyse lab noticed (#2624): with `--reinstall` on, a machine that had already reinstalled in this run was logged as `exit (installed already; --reinstall to install again)`, advice to pass the flag that was already passed. The `AlreadyInstalled` arm of the `match` now has a guard, `BootDecision::AlreadyInstalled if state.reinstall =>`, ahead of the plain arm. A match guard is an extra `if` on a pattern: the arm runs only when the pattern matches *and* the condition holds, otherwise Rust tries the next arm, so the two wordings sit side by side and the compiler still checks that every `BootDecision` is handled. Under `--reinstall` the line is now `exit (reinstalled already in this run)`, and the "installed" line says it gets exit "for the rest of this run", not "from now on".

"Once per run" had a hole, and the 0.3.5 Wyse lab fell into it on 5 December (#2885). A `relish netboot --reinstall --wipe <mac>...` run stopped for a reason its log doesn't give, and was started again with the same command. The new run began with an empty `reinstalled` list, so every MAC that `--wipe` named was armed again. One of those machines had installed hours earlier, been claimed, and was by then the live cluster's leader. It rebooted, its firmware tried the network, and relish wiped it without a word, exactly as told. The list lived in memory, so it died with the process. The record on disk, `netboot-installed.json`, survived, but `--reinstall` ignored it on purpose.

So a `--reinstall` run now writes to the record too. `InstalledMachine` gained a field:

```rust
/// When a `--reinstall` run last installed it, in seconds since the
/// Unix epoch; `None` if none has.
#[serde(default, skip_serializing_if = "Option::is_none")]
pub reinstalled_at: Option<u64>,
```

`InstalledRecord::remember_reinstall` sets it, adding the machine if the record didn't have it, and a later `--reinstall` run gives `exit` to any machine whose `reinstalled_at` is less than 24 hours old (`REINSTALL_HOLD`). Why only installs from a `--reinstall` run, and not every recent install? Because installing a few machines, finding a bug in the image and reinstalling them an hour later is the usual reason to pass `--reinstall`, and it's deliberate. A restarted `--reinstall` run is the case that bites. For the times you really do want the same machines again, `--reinstall-again` lifts the hold. clap's `requires = "reinstall"` refuses it on its own, since without `--reinstall` there's nothing to lift.

The boolean `decide` used to take couldn't hold three answers any more, so it became an enum:

```rust
pub enum Reinstall {
    Off,
    HoldRecent { now: u64 },
    All,
}
```

`HoldRecent` carries the time with it, so `decide` stays a pure function a test can call with any clock it likes. The HTTP handler picks the variant with one `match` on a tuple:

```rust
let reinstall = match (state.reinstall, this_run, state.reinstall_again) {
    (false, _, _) | (true, true, _) => Reinstall::Off,
    (true, false, false) => Reinstall::HoldRecent { now },
    (true, false, true) => Reinstall::All,
};
```

Matching on a tuple checks all three flags at once, `_` matches anything, and `|` joins two patterns into one arm. The compiler checks that the arms cover all eight combinations, which three nested `if`s wouldn't. A held-back machine gets its own `BootDecision::ReinstalledRecently { at }` and its own log line, `exit (a --reinstall run installed it 3 h 5 min ago, within the last 24 h; --reinstall-again to install it again)`, and the startup banner names the held-back machines before anything boots.

The same evening showed a second problem, in the banner. With a terminal attached, it printed `--wipe: wiping the disk of <macs> without asking` and, two lines later, `a machine whose disk isn't blank asks here first`. Read together, the listed machines seem to get a question too. They don't. The question is for every *other* machine, and the line now says `any other machine whose disk isn't blank asks here first` whenever `--wipe` lists anything. Both lines come from `wipe_summary`, a plain function returning `Vec<String>`, so a unit test reads them side by side, not a person squinting at a terminal.

What doesn't the hold fix? A machine more than a day past its install would still be wiped if `--wipe` named it and it reached the network while relish ran, and so would one installed from a different directory. That needed a stronger rule, and a decision only the maintainer could make, because it costs something: you can no longer reinstall a running cluster unattended. On 17 December the call came: never wipe a disk that holds a node's data without asking at the terminal, whatever `--wipe` says.

#### A label the installer can read

The rule needs the installer to tell a node's disk from a disk that merely has Reliaburger OS on it. An installed machine that nobody claimed holds nothing; wiping it loses an image you can download again. A claimed one holds the node's identity, its share of the Raft log and its volumes. Where should the difference live?

The obvious place is a file, say `/etc/reliaburger/node.toml`, which prepare writes last. But the installer would have to mount the data partition to look, and the data partition is btrfs. The installer runs from RAM, its kernel modules are picked by hand (`image/tests/installer_modules.py` checks the list), and btrfs isn't among them. Adding it grows the image every netboot downloads, and mounting a filesystem the installer may be about to destroy, even read-only, is one more thing to go wrong on a disk that's half there. Asking relish, or the cluster, whether the machine is a member needs a network round trip the installer can't trust anyway: the machine is the one asking.

So the marker is the filesystem's label. A btrfs superblock carries a label, and `lsblk` reads it from user space through libblkid, which knows btrfs without the kernel driver. The image ships the data partition as `reliaburger-data`, and once `node.toml` is in place, `bun appliance prepare` relabels its filesystem:

```rust
pub const NODE_DATA_LABEL: &str = "reliaburger-node";
```

`mark_node_disk` runs `btrfs filesystem label /` to read the label and, if it isn't that one yet, `btrfs filesystem label / reliaburger-node` to set it, which btrfs allows on a mounted filesystem. Prepare calls it when it finds `node.toml`, and so does bun on every start on an appliance, next to `name_host`, so nodes prepared before this change get the label on their next boot. The GPT partition name stays `reliaburger-data`, because the installer's "this disk holds Reliaburger OS, boot it" test reads that one, and it should go on recognising a claimed node.

The best part is what the installer needed for relish: nothing. `ask-to-wipe` already posts `lsblk -nbpPo NAME,TYPE,SIZE,PTTYPE,FSTYPE,LABEL,PARTLABEL`, and the `LABEL` column was always there. relish reads it:

```rust
pub fn holds_node(&self) -> bool {
    self.label.as_deref() == Some(NODE_DATA_LABEL)
        || self
            .volumes
            .iter()
            .any(|volume| volume.label.as_deref() == Some(NODE_DATA_LABEL))
}
```

`as_deref` turns an `Option<String>` into an `Option<&str>`, borrowing the string inside rather than moving it, so it compares with a `&str` constant. `any` stops at the first volume that matches. And `without_asking` checks it before the `--wipe` list:

```rust
if report.is_blank() {
    Some(WipeDecision::Install)
} else if report.holds_node() {
    None
} else if mac.is_some_and(|mac| pre_approved.contains(&mac)) {
    Some(WipeDecision::WipeAndInstall)
} else {
    None
}
```

`None` means "ask", so a node's disk falls through to the operator's answer like any unlisted machine. With no terminal, `Answer::NoTerminal` declines, and the log line says why: `leaving it alone (it holds a node's data, and there's no terminal to ask on)`. The question itself ends the summary with `it holds a Reliaburger node's data`, so the operator knows this `y` costs a member of the cluster. The banner changed to match: `--wipe: the disks of <macs> are wiped without asking, unless one holds a node's data`.

That leaves the one path that doesn't go through relish: `reliaburger.wipe=1` typed on a kernel command line by hand. It has no terminal to ask on, so the installer refuses it for a node's disk. A small script, `holds-node`, runs `lsblk -nlo LABEL` and greps for the label with `-x`, a whole-line match, so `old-reliaburger-node` doesn't count. If lsblk fails, it answers "yes, a node": not knowing mustn't be what lets a wipe through. Its tests run it against a fake `lsblk`, and one of them reads `NODE_DATA_LABEL` out of `prepare.rs`, so the shell script and the Rust constant can't drift apart unnoticed.

Is a label a strong guard? Against a person, yes: it turns "this flag wipes these machines" into "this flag wipes these machines, unless one has become a node", which is what the person meant on 5 December. Against a hostile machine it's nothing, and doesn't need to be: a machine that hides its label only loses its own disk.

Even for a person, it's best effort, and the manual says so. `mark_node_disk` logs a failed `btrfs filesystem label` and carries on, because a node that can't relabel its disk should still start. That node keeps `reliaburger-data`, and `--wipe` erases it without asking. Bun tries again on every start, so a passing failure heals at the next boot, but a lasting one never does. There's also a window: prepare writes `node.toml` first and sets the label after, so for a moment the disk holds a node and doesn't say so; a machine that loses power in that moment stays unlabelled until Bun's next start. And nothing ever takes the label off. A node removed from its cluster keeps it, so reinstalling that machine always needs a `y` at a terminal, `--wipe` or not. That's the safe way to be wrong: a question too many costs a keystroke, and a wipe too many costs a node.

One more gap remains. A node is marked only once `node.toml` exists, so one that's still enrolling has no label yet; it holds a join token at most.

#### A no that switches the node off

The guard's first version had a sting in its tail. After a no, the installer printed `/dev/mmcblk0 is untouched; powering off in 60 s` and did just that. For a second-hand Wyse with ThinOS on it, that's right: nobody wants it, so off it goes. For a node, it's an outage. A `--reinstall` run that reaches a live node by mistake, with no terminal to ask on, declines the wipe and then switches the node off. Off is better than wiped. Off is still not what anyone asked for (#3023).

What should happen instead? The node should come back, on its own, with nobody walking to the machine. And the installer already knows how to send a machine back to its disk. When it network-boots onto a disk with a `reliaburger-data` partition and nobody asked for a reinstall, it puts that disk's boot entry first in the firmware's boot order, sets `BootNext` to it and reboots. `BootNext` is a UEFI variable naming the entry to boot once, next time, ahead of `BootOrder`; `efibootmgr -n` writes it. So a declined disk that holds Reliaburger OS can take exactly that path.

We could have skipped the firmware altogether with kexec, which loads a new kernel from the running one and jumps into it. It's faster, because the machine never goes back through POST. But the installer doesn't carry kexec-tools, and the installed system is a set of UKIs that systemd-boot chooses between, with boot counting deciding when a slot has failed too often. A kexec would have to pick a UKI itself and step around both. Going through the firmware boots the node exactly as a power-on would, through the same steps the installer already takes for an installed disk. Slower and boring beats fast and new, for the one code path that runs when something has already gone wrong.

So the decline path became a script of its own, `leave-disk`:

```bash
if labels=$(lsblk -nlo PARTLABEL "$disk") && grep -qx reliaburger-data <<<"$labels"; then
    if entry=$("$libexec/boot-entry" "$disk") && efibootmgr -q -n "$entry"; then
        say "$disk is untouched, and it holds Reliaburger OS; booting it (boot entry $entry, now first)"
        systemctl reboot
        exit 0
    fi
    say "$disk is untouched, and it holds Reliaburger OS, but no boot entry could be made for it"
fi
say "$disk is untouched; powering off in 60 s"
sleep 60
systemctl poweroff
```

It reads the GPT partition names, not the filesystem label: the question here is "is this Reliaburger OS?", not "is this a node?", and an installed machine that nobody claimed boots too. `grep -x` matches whole lines, so `old-reliaburger-data` doesn't count, and `<<<"$labels"` (a "here string", bash feeding a variable to a command's stdin) sidesteps a race that `lsblk | grep -q` has under `pipefail`: `grep -q` can exit at its first match before `lsblk` finishes writing, and `lsblk` then dies of a broken pipe. If lsblk fails, the disk counts as foreign. Booting something it can't read is no better than switching it off.

The failure branch matters as much as the happy one. If the firmware refuses the new entry, rebooting anyway would only network-boot the installer again, which asks again, which declines again: a loop with the node off in all but name. Powering off, as before, at least ends the run with a machine someone can switch on.

`boot-entry` is the old `boot_disk_first` shell function, moved into a file of its own so `install` and `leave-disk` share one copy. The installer calls `leave-disk` with `exec`, which replaces the installer's bash process with the script rather than starting a child, so whatever `leave-disk` does is the last thing the installer does. Both declines go there: relish's no, and `reliaburger.wipe=1` meeting a node's disk, which used to end in `FAILED`, with the machine left running the installer until someone switched it off.

Why separate files, rather than a function inside `install`? Because `install` can't run on a laptop. It reads `/proc/cmdline`, sources `/usr/lib/os-release`, and streams a disk image. `leave-disk` takes one argument and calls five commands, so its tests put fake `lsblk`, `efibootmgr`, `systemctl`, `sleep` and `uname` scripts first on `PATH` and run the real thing. The fake `efibootmgr` keeps a little boot-entry table in a file, so the test can check that the new entry went first in `BootOrder` and that `BootNext` names it. A declined node's disk reboots, and never sleeps or powers off; a ThinOS disk, a blank partition table, a near-miss name, an unreadable disk and a firmware that won't take the entry all sleep 60 s and power off. What the fakes can't show is a real Wyse's firmware honouring `BootNext` after a decline, and the node rejoining its cluster. That's for the lab.

#### Why a machine can't approve its own wipe

Look at what each endpoint accepts. `POST /disk` takes lsblk output and returns a random ticket. It never returns a decision, and nothing in the body is a decision: the only things a report can influence are whether the disk looks blank and whether it looks like a node's, and the second can only add a question. `GET /disk/<ticket>` reads. There's no `PUT`, no `POST` to a ticket, no `?answer=yes`, and a test sends all four write methods to a ticket and expects `405 Method Not Allowed`. The decision comes from exactly two places: a line typed on the terminal's stdin, or the `--wipe` list on the command line. Neither is reachable over the network.

Why tickets rather than polling by MAC? Because MACs are easy to fake. If the installer polled `GET /disk?mac=…`, any machine on the LAN could post a blank-looking report under a Wyse's MAC, collect an `install`, and the real Wyse would read that answer as its own. With tickets, each report gets its own question and its own answer, and the installer only ever reads the answer to *its* report. It also refuses `install` for a disk it saw was used ("that answer wasn't for this disk"), so only the word `wipe` lets it write over anything.

That doesn't make the network trusted. A machine can still lie about its own disk, but all it achieves is wiping itself, which it could do anyway. And a forged report under someone else's MAC shows up as a second question about the same machine, which an operator who's paying attention will notice. The `--mac` allow-list has the same limit: it trusts what the switch tells it.

A "no" means no for the rest of the session. `DiskSession` remembers the machine, its next `boot.ipxe` is an `exit 1` that sends it to its own disk, and it never gets an entry in `netboot-installed.json`, since its installer reports no install, so the next `relish netboot` run asks afresh. The installer prints why on the console, then boots the disk if it holds Reliaburger OS and powers off if it doesn't.

#### Asking from async code

The HTTP handler can't block waiting for a human, and several machines may report at once. So each report spawns a task that sends a `Question` down a channel and awaits its answer:

```rust
let (reply, answer) = oneshot::channel();
let question = Question { machine, summary, deadline: Instant::now() + state.question_timeout, reply };
let answer = if operator.send(question).is_ok() {
    answer.await.unwrap_or(Answer::NoAnswer)
} else {
    Answer::NoAnswer
};
```

A `oneshot` channel carries exactly one value, from one sender to one receiver: here, the answer back to the task that asked. Moving `reply` into the `Question` moves the right to answer along with it, so whoever ends up holding the question is the only one who can answer it. If that side drops it without answering, `answer.await` returns an error and `unwrap_or` turns it into `NoAnswer`, which declines. A bug that loses a question can't wipe a disk.

One task, `ask_operator`, reads questions off that channel and asks them one at a time, so ten Wyses booting together become ten prompts in a row, not ten prompts fighting over one line of input. It waits with `tokio::time::timeout_at(question.deadline, lines.recv())`. The deadline is counted from the report, not from when the question appears, so a question stuck in the queue behind a slow operator still runs out on time. Before each question it throws away any lines typed since the last one: an Enter pressed twice shouldn't answer a question nobody has read yet.

stdin is the awkward part. Reading a terminal is a blocking call, and tokio can't cancel a blocking read once it starts, so tokio's own documentation suggests a dedicated thread for interactive input. `relish netboot` starts one `std::thread` that reads lines and sends them into an unbounded `mpsc` channel, and only when `std::io::stdin().is_terminal()` says there's a person there. Run it from a script, or in CI with `< /dev/null`, and there's no operator at all: every used disk that `--wipe` doesn't list is left alone. CI's `relish-netboot-install.sh` now writes a GPT and an ext4 filesystem labelled `ThinOS` onto the VM's disk first and passes `--wipe <the VM's MAC>`, so every lab build installs over a used disk.

### Watching a boot you can't see

The Wyse lab's first fallback test went like this: stage a broken update, reboot, and wait while `reliaburger-boot-check` gives bun 120 seconds, gives up, and reboots. Three times. Then systemd-boot falls back and the old version comes up. All of that printed to a monitor, and the 3040 has no serial port, so the lab record for that step was a set of phone photos of a screen. A boot that never gets as far as SSH (a kernel panic, an initrd that can't find its disk) leaves nothing to read afterwards at all.

So `relish netboot --stream-logs` has the machines send their boot logs to it over UDP, and prints them among its own lines:

```
log 6c:4b:90:12:34:56: reliaburger: bun not healthy after 120 s on OS 2026.47.228
```

The kernel already knows how to do the sending. [netconsole](https://docs.kernel.org/networking/netconsole.html) is a console like `tty0` or `ttyS0`, except that each line it prints goes out as a UDP packet. It runs inside the kernel, with no userspace, so it carries panics and oopses too. The usual way to set it up is `netconsole=` on the kernel command line, and that's exactly what we can't use: the UKI's command line is part of the signed file, built once in CI, and the operator's address is different in every lab. netconsole has a second way in, though. With `CONFIG_NETCONSOLE_DYNAMIC`, which Ubuntu's kernel has, a target is a directory in configfs, and a few `echo`s make one:

```bash
nc=$configfs/netconsole/reliaburger
mkdir -p "$nc"
echo "$dev" >"$nc/dev_name"
echo "$src" >"$nc/local_ip"
echo "$address" >"$nc/remote_ip"
echo "$port" >"$nc/remote_port"
[ -n "$remote_mac" ] && echo "$remote_mac" >"$nc/remote_mac"
echo 1 >"$nc/enabled"
```

That's the core of `/usr/lib/reliaburger/netlog`, which `reliaburger-netlog.service` runs once the network is online. It reads the target from `reliaburger/netlog.conf` on the ESP (one line, `target=192.168.1.20:6666`), finds the interface and source address with `ip route get`, and asks the neighbour table for the next hop's MAC. Without a MAC, netconsole broadcasts, which still reaches a listener on the same LAN. No `netlog.conf`, or one that doesn't parse, and the script says why and exits 0. Boot logs are a lab aid. They must never be the reason a boot fails.

Three things needed more than the `echo`s.

**The start of the boot.** netconsole only sends what the kernel prints after it starts, and by the time the network is up the kernel has been talking for ten seconds. Those lines are still in its ring buffer, so the script reads `dmesg` once, just before it enables the target, and sends the lines itself through bash's `/dev/udp/<address>/<port>`, which opens a UDP socket when you redirect to it. A marker in `/run` keeps that to once per boot.

**Userspace lines.** "bun not healthy" comes from a shell script, not the kernel. journald can forward everything to the kernel log with `ForwardToKMsg=`, but it's all or nothing, and we want five units, not the whole journal. So the script writes a runtime drop-in for each of them (`reliaburger-boot-check`, `reliaburger`, `reliaburger-seed`, `reliaburger-time-wait`, and the installer's `reliaburger-install`) with `StandardOutput=kmsg`, then runs `systemctl daemon-reload`. `kmsg` means the journal *and* the kernel log. The first version wrote `journal+kmsg`, which reads like the obvious spelling and isn't one: systemd accepts `journal+console` and `kmsg+console`, but not that. It didn't fail, either. It logged `Failed to parse output specifier, ignoring: journal+kmsg` during the reload, and the units went on writing to the journal alone, so the kernel's own lines streamed and boot-check's never did. The unit tests passed, because they checked the drop-in's text rather than what systemd made of it; only booting the image showed it, and the test now pins the value to systemd's list. A drop-in in `/usr` would have been simpler, and it would have broken CI. Those units print `journal+console` today, and the QEMU boot tests read their lines off the serial console. `kmsg` sends them to the kernel log instead, which reaches the console only if the console log level lets info lines through. `kmsg+console` would keep the direct path too, and print every line on the console twice, once from journald and once from the kernel, which doubles what a test counts. The runtime drop-in leaves a boot that isn't streaming exactly as it was. Two settings finish the path: `MaxLevelKMsg=info` in journald's drop-in, since journald otherwise forwards only notice and worse, and `dmesg -n 7`, since netconsole obeys the console log level like every other console.

**Where it starts.** The plan had this unit in the initrd, so it would catch an initrd that can't find its disk. The image's initrd turned out to be the wrong place: it has no network drivers (we cut them to keep the UKI small) and nothing that mounts the ESP. So the unit runs in the real root, after `network-online.target`, and the `dmesg` backlog covers what the initrd printed. A machine that dies before its network comes up still needs the monitor. The installer is different: its whole system *is* an initrd, with networking, so it runs the same script there, taking the target from `reliaburger.netlog=` on the command line that `relish netboot` writes. After writing the image, the installer mounts the new disk's ESP and writes that target into `reliaburger/netlog.conf`, so the installed system streams on every boot after. One test keeps the two copies of the script byte for byte the same.

On relish's side, the listener in `src/relish/netboot/netlog.rs` is a loop around `recv_from`. Each datagram becomes lines, and each line gets a name. The DHCP servers already see every PXE client's MAC, and a client asking on UDP 4011 asks from its own address, so `dhcp::serve` gained a second callback, `seen(address, mac)`, and the listener looks the sender up in what it filled in. That covers iPXE, and not much else. The installer and the installed system ask the LAN's DHCP server for their own addresses, with a client ID that systemd-networkd makes up rather than the MAC, so a router can give them a different address from iPXE's, and their lines would arrive from a stranger. So the script's first line on each boot, its hello, names the interface's MAC (`reliaburger-netlog: streaming from 10.0.0.77 (enp1s0 52:54:00:12:34:56) to …`), and when relish answered that MAC, the address is the machine's from then on. A hello naming a MAC relish never answered names nothing, so `relish machines logs`, which answers nobody, labels every sender by its address:

```rust
pub fn sender(&self, address: Ipv4Addr) -> Sender {
    match self.by_address.get(&address) {
        Some(mac) => Sender::Served(*mac),
        None => Sender::NotServed(address),
    }
}
```

The map lives behind a `std::sync::Mutex`, not tokio's. The DHCP side updates it from a synchronous callback, which can't `.await` a tokio lock, and neither side holds it across an `.await`: one lookup or one insert, then it's released. That's the one case where the standard library's mutex is the right tool in async code.

Nothing on this port is authenticated. Anyone on the LAN can send it lines, so the listener only prints and appends, marks a sender it never served as `log <address> (not served):`, and replaces control characters with `?`, so a packet can't clear your terminal or turn it red. Lines go through the same `Log` closure as the DHCP, TFTP and HTTP lines, so they print the same way, and to `<netboot dir>/logs/<mac>.log`, written before the line prints, so a line on the screen is already on disk. That took a `flush()` as well as the write: tokio's `File` hands each write to a blocking thread and returns before it lands, and a unit test that read the file straight after the second line printed found only the first, once, on a loaded CI runner. For a lab where nothing is being served, `relish machines logs` runs only the listener.

"Only prints and appends" sounded harmless until the 0.3.3 audit counted file handles. The first version gave every sender a file named after it, `logs/<address>.log` for a stranger, and kept each one open for the life of the process. UDP source addresses are trivial to forge, so one host sending a datagram from each of 2,000 addresses gave relish 2,000 files and 2,000 descriptors. macOS gives a shell 256. Past that, `open` fails with `EMFILE`, and not only for the listener: the HTTP server in the same process can't accept the next machine's connection either. Now a sender relish never served goes to one shared `unserved.log`, each line prefixed with its address, so strangers cost one file however many of them there are. Served machines still get a file each, but only 64 stay open: when a 65th is needed, the one written longest ago is closed, and since files open in append mode, reopening it later loses nothing. Finding "longest ago" takes a counter, not a clock. Each write bumps `writes`, each open file remembers the count at its last write, and `min_by_key` picks the smallest. And every file stops at 64 MiB, a hundred times a whole boot's kernel log, with one line on the screen to say so. The first cut of this forgot `relish machines logs`, which answers nobody over DHCP, so every node streaming to it became a stranger and CI's OS-update test, which reads the node's own file, waited 25 minutes for a hello that had arrived in `unserved.log`. There the hello is the only name a machine has, so `Peers::listening_only()` lets a hello name its machine, as it does for a machine `relish netboot` answered. A hello can name any MAC, so it does that for at most 64 machines; the 65th stranger shares `unserved.log`. That keeps the bound: 66 files at most, each capped.

**A quieter screen.** Streaming everything is right for one Wyse on the bench. Three machines installing at once is another story: each sends its whole `dmesg` backlog, a few hundred lines, then every kernel line after it, and the installer's dozen lines that say what's actually happening scroll past in the middle. The homepage's netboot recording is 110 columns by 32 rows, so it couldn't stream at all. So `--stream-logs` takes a value now. With none, or `=all`, nothing changes. With `=units`, the screen shows only the boot units' lines, the script's own and kernel panics; every line still goes to `os/logs/<mac>.log`, so a lab record loses nothing.

Telling a unit's line from the kernel's is the interesting part, because netconsole sends neither a facility nor a source, only text. The text has structure, though. A kernel line arrives as `[    9.412871] r8169 …`, the timestamp the kernel puts on each console line (the `dmesg` backlog has the same). A unit's line went through journald on its way to the kernel log, and journald puts a syslog tag in front, the program's name and process ID: `[    9.412871] install[412]: reliaburger-install: target /dev/mmcblk0`. The boot check writes to `/dev/kmsg` itself, with no tag. The script's own lines (the hello, the backlog's start and end) carry no timestamp at all. Under all of that, every line our boot units print starts with their own tag: `reliaburger:`, `reliaburger-<unit>:` or bun's `bun:`. The image's tests already lean on it (they wait for `reliaburger: bun healthy`). So `kind` strips the timestamp and the syslog tag if they're there, and calls the line a unit's when the first word of what's left is one of those tags. A kernel line that mentions `reliaburger_fw` or says `reliaburger:` halfway along stays a kernel line, and so does `systemd[1]: Starting reliaburger.service`. A panic, an oops or a `BUG:` always prints, whatever the mode: those are the lines you'd have photographed off the monitor.

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, clap::ValueEnum)]
pub enum StreamLogs {
    #[default]
    All,
    Units,
}

impl StreamLogs {
    pub fn shows(self, line: &str) -> bool {
        match self {
            StreamLogs::All => true,
            StreamLogs::Units => kind(line) != LineKind::Kernel,
        }
    }
}
```

`clap::ValueEnum`, which Chapter 1 used for `--output`, makes clap accept `all` and `units` and refuse anything else while it parses, with the list of choices in the error. A flag whose value is optional takes three more settings:

```rust
#[arg(long, value_name = "WHICH", value_enum,
      num_args = 0..=1, require_equals = true, default_missing_value = "all")]
stream_logs: Option<StreamLogs>,
```

`num_args = 0..=1` says the flag takes zero or one value, and `default_missing_value = "all"` is what clap fills in when it gets zero. The field is an `Option`, so it has three states without a second flag: `None` (no `--stream-logs` at all, nothing streams), `Some(All)` and `Some(Units)`. `require_equals = true` is the one that's easy to forget. Without it, `relish netboot --stream-logs os` would read `os`, the netboot directory, as the flag's value, and fail with "invalid value 'os'". With it, a value has to be written `--stream-logs=units`, and a word after a bare `--stream-logs` stays the positional argument it was. A test pins all of it: `--stream-logs`, `=all`, `=units`, `--stream-logs lab` (directory `lab`, every line) and `=kernel` refused.

The filter sits after the file write in the listener's loop, not before it, so the rule "a line on the screen is already on disk" still holds, and now so does "every line is on disk, on the screen or not". The test sends a mixed boot in one datagram, in both modes, and checks the file holds every line and the screen exactly the ones `shows` keeps. A snapshot test (`insta`) pins what `=units` leaves on screen for that boot: the hello, the backlog markers, the installer, the boot check, bun's start script and bun, and the panic, with no `r8169`, `EXT4-fs` or `audit:`.

The script's unit tests run it against stubs for `ip`, `modprobe` and `dmesg`, with a temporary directory standing in for configfs, and a UDP socket on loopback as the operator's machine. They check what the script writes, not what systemd and the kernel make of it, which is how `journal+kmsg` got through, and a second slip with it: the installer's copy of the unit had no `[Install]` section, so the preset line `enable reliaburger-netlog.service` enabled nothing, and the installer never streamed. A preset enables a unit through the `WantedBy=` in that section, and a unit without one is "static". So the QEMU tests now run with streaming on. The netboot install test passes `--stream-logs` and wants the installer's lines and the installed system's boot check among relish's, under the VM's MAC. The fallback test writes `netlog.conf` onto the disk's ESP with mtools before the first boot, runs `relish machines logs` beside it, and wants every failed try and the fallback in what arrived.

**Changing it later.** `--stream-logs` decides at install time. After that, a lab moves: the laptop gets a new address, or you want the logs off once the machines are in a cupboard. Unplugging a disk to delete a file from its ESP isn't an answer, so `relish os boot-logs --to <address>[:<port>]` and `--off` change it on a claimed cluster. The file stays the only state. relish asks each node's bun (`POST /v1/os/boot-logs`), and bun rewrites or deletes `netlog.conf` on its own ESP, so the next boot, and every boot after an OS update, reads what you set. Nothing goes through Raft: each node's setting lives on that node's disk, which is also the only place its boot can read it before bun starts.

The target is a small type in `src/os/netlog.rs`, shared by bun and relish:

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NetlogTarget {
    pub address: Ipv4Addr,
    pub port: u16,
}

impl FromStr for NetlogTarget {
    type Err = NetlogError;

    fn from_str(value: &str) -> Result<Self, NetlogError> { … }
}
```

`FromStr` is Rust's "parse me from a string" trait: implementing it is what makes `"10.42.0.1:7000".parse::<NetlogTarget>()` work, and it's also all clap needs to take the type as a flag's value. `to: Option<NetlogTarget>` in the `BootLogs` subcommand means a bad address is refused while the command line is parsed, with clap's usual error, before relish dials anything. The rules are the boot script's: IPv4 only, since netconsole takes nothing else, and 6666 when no port is given. At first they were only nearly the script's. Rust's `u16` parser accepts `+7000`, which the script refuses, and Rust's `Ipv4Addr` refuses `010.0.0.1`, which the script accepted as ten. The review of the 0.3.3 train found both. Accepting leading zeros everywhere would have been the smaller change and the wrong one: `ip route get`, which the script asks for the interface, and bash's `/dev/udp` may read `010` as octal eight, so a node could route to one machine and send to another. So both sides now take digits only, with no sign and no leading zero, in the port as in the address. Rust's `Ipv4Addr` already parses that way, so the change there is a small `decimal` helper for the port, and the script gains a `0?*` pattern (a zero followed by at least one more character) in both checks. Each side's tests carry the same edge cases. The Rust side is stricter in one way: it refuses a broadcast, multicast, unspecified or loopback address, which the script would accept and which would send a node's kernel log to every machine on the LAN, or to nowhere. The parser for `netlog.conf` itself follows the script line for line, and its tests feed it the same kinds of input the script's tests use: comments, carriage returns, unknown keys and a second `target=`. So `relish os boot-logs` shows what the next boot will do, not what we hope it will.

On the wire, the target is the string `"10.42.0.1:6666"`, not an object with two fields. Deriving `Serialize` would have given the object, so the type implements it by hand, in one line: `serializer.collect_str(self)` writes whatever `Display` prints. `Deserialize` goes the other way through `FromStr`, so a node also refuses a bad target in a request body, whoever sent it. The request body is read strictly, too. serde treats a missing `Option` field as `None`, so `{}`, or a misspelt `{"too": …}`, would have meant "off". `#[serde(deny_unknown_fields)]` refuses the misspelling, and a `deserialize_with` function on `target` turns off the missing-means-`None` rule, so off has to be asked for as `"target": null`.

Writing the file is the easy half. A change should also take effect without a reboot, or turning logs on to watch a misbehaving node is no use. So after writing a target, bun restarts `reliaburger-netlog.service` with `systemctl restart`. The script was already written to run twice: it disables a netconsole target before changing it, and its `/run` marker stops it resending the `dmesg` backlog. The restart's hello line reaches the listener within a second. For `--off`, bun deletes the file and writes `0` to the target's `enabled` in configfs. Both are best effort: the file is what matters, so if either fails, the node answers with a `warning` saying the change waits for the next boot, rather than an error that would make you think nothing changed. The file system work runs under `tokio::task::spawn_blocking`, because the ESP is an automount and the first touch may wait for the kernel to mount a FAT partition, which an async task mustn't block on.

The first version restarted the unit with `--no-block`, which returns as soon as systemd has queued the job, and called that success. The review of the 0.3.3 train found the hole: the unit's `ExecStart=-` and the script both treat every failure as fine, because a boot must never fail over its logs. No route to the listener, no netconsole module, a target the kernel refused: each one exits 0, and relish printed "Boot logs go to … from now on" all the same. So now bun waits. The unit is a oneshot, so a plain `systemctl restart` returns once the script has finished, and bun gives it 45 seconds, more than the unit's own `TimeoutStartSec=30`, so systemd gives up on the script before bun gives up on systemd. Then bun reads what the kernel was told: `enabled`, `remote_ip` and `remote_port` in the target's configfs directory. If they don't say "on, to this address and port", the node answers with a warning, and the reason comes from the script itself, its last `reliaburger-netlog:` line in the journal since the restart (`journalctl --since=@<seconds>`). The script's exit code can't say why; its words can. The configfs directory, the restart and the journal reader are all fields of `NetlogPaths`, so the tests point them at a temporary directory, `true` and a `sh -c 'printf …'` that plays the journal.

The routes are guarded differently. Anyone with a token may read where a node sends its logs. Changing it sends the node's whole kernel log, in cleartext, to any address on the LAN, so it takes an unscoped admin, like an OS rollout, and it's audited as `os.boot_logs_set`, with the target (or `off`) in the record's details. The handler adds it with `crate::bun::audit::annotate` once the body has parsed, so the record says where the logs went, not only that something changed. The QEMU OS update test drives it end to end: it turns boot logs on with `relish os boot-logs --to` on the running node, waits for the hello, rolls the update, and wants the new version's boot to stream from the same file, then turns them off and reads `off` back.

What it isn't is log shipping. It's UDP, with no retries and no order beyond the network's, and the lines cross the LAN in cleartext, with addresses and bun's errors in them. That's why it's off unless you ask. A claimed node's logs already go through the cluster's own pipeline.

## Updating a read-only system

An appliance you can't update is a time bomb, and the whole point of the A/B layout is to make updates boring. The update path has three parts: something stages a new version into the idle slot, systemd-boot tries it a limited number of times, and a health check decides whether it stays.

### Staging: bun checks, sysupdate copies

systemd-sysupdate writes new versions into A/B slots, driven by `.transfer` files. It can download by itself, but it only verifies downloads with GPG, and we already have an Ed25519 trust chain. So the transfers read from a local directory, and something we trust fills that directory first. Now that's bun ([Rolling it across the fleet](#rolling-it-across-the-fleet) below). During the spike it was a shell script, `os-stage`, which fetched the signed `SHA256SUMS`, checked the signature, downloaded the UKI and both `/usr` images, checked their hashes, moved them into root-only `/var/lib/reliaburger/os-staging`, and ran sysupdate. The `/usr` transfer:

```ini
[Transfer]
ProtectVersion=%A
Verify=no

[Source]
Type=regular-file
Path=/var/lib/reliaburger/os-staging
MatchPattern=reliaburger-os_@v.usr.@u.raw.zst

[Target]
Type=partition
Path=auto
MatchPattern=reliaburger_@v
MatchPartitionType=usr
PartitionFlags=0
ReadOnly=1
InstancesMax=2
```

The `@` patterns are sysupdate's capture groups: `@v` is a version, `@u` a partition UUID. So `reliaburger-os_2026.40.23.usr.<uuid>.raw.zst` in the staging directory becomes a partition labelled `reliaburger_2026.40.23` with that UUID. `Verify=no` is honest here, because whatever staged the files (bun now, `os-stage` then) already verified everything, and `ProtectVersion=%A` stops sysupdate from overwriting the version we're running. `InstancesMax=2` means two slots, so the next version goes into `_empty` the first time and into the older slot after that.

The UUID matters more than it looks. mkosi names each split `/usr` image after its partition UUID (`SplitName=usr.%U`, in the repart file earlier), and `@u` carries it into slot B. The new UKI's `usrhash=` implies that UUID, and that's how the verity generator finds the right slot at boot. Without it, the new kernel would boot and find no `/usr`.

The UKI transfer targets the ESP:

```ini
[Target]
Type=regular-file
Path=/EFI/Linux
PathRelativeTo=boot
MatchPattern=reliaburger-os_@v+@l-@d.efi \
             reliaburger-os_@v+@l.efi \
             reliaburger-os_@v.efi
# Writable: systemd-boot renames the file to count down its tries (+2-0,
# +1-1, +0-2), which a FAT read-only attribute would stop.
Mode=0644
TriesLeft=2
TriesDone=0
InstancesMax=2
```

On node-05 of the lab cluster, `os-stage` took 14 s end to end, and the new UKI landed as `reliaburger-os_2026.40.23+3-0.efi`. It had three tries then; it has two now, and [the second Wyse run](#the-second-wyse-run) says why.

### Three tries, then fall back

That file name is the whole boot-counting protocol. `+3-0` means three tries left, none done. systemd-boot prefers the newest entry, and before starting a counted one it renames the file on the ESP: `+2-1`, then `+1-2`, then `+0-3`. An entry with no tries left sorts behind everything else, so the next boot falls back to the previous UKI, whose `usrhash=` points at the previous `/usr` slot. Nobody has to touch anything.

The other half is `systemd-bless-boot`, which removes the counter (renaming the file to plain `reliaburger-os_2026.40.23.efi`) once the boot reaches `boot-complete.target`. So the question "did this version work?" reduces to "what has to happen before `boot-complete.target`?". For us, bun has to be healthy:

```ini
[Unit]
Description=Reliaburger boot check
After=network-online.target
Wants=reliaburger.service
Before=boot-complete.target

[Service]
Type=oneshot
RemainAfterExit=yes
StandardOutput=journal+console
ExecStart=/usr/lib/reliaburger/boot-check

[Install]
WantedBy=multi-user.target
RequiredBy=boot-complete.target
```

`Before=` is ordering only; `RequiredBy=` makes the target fail if this unit fails. It isn't ordered after `reliaburger.service`, though it once was: a machine with no seed waits for a claim instead of starting bun (see [Becoming a node](#becoming-a-node)), and a unit ordered after bun would wait with it, forever. So the script itself waits while `bun appliance prepare` is still running, counts the claim API answering as healthy, and starts bun's clock only once prepare is done. The script behind it polls bun's `/v1/health` for up to 300 s. On success it prints `reliaburger: bun healthy` to the console, which every boot test in CI and the lab waits for. On failure:

```sh
counted() {
    # systemd-boot sets this only when the entry has tries left (+N).
    [ -e /sys/firmware/efi/efivars/LoaderBootCountPath-4a67b082-0a4c-41cf-b6c7-440b29bb8c4f ]
}
…
echo "reliaburger: bun not healthy after 300 s on OS ${IMAGE_VERSION:-unknown}"
if counted; then
    echo "reliaburger: counted boot failed, rebooting (systemd-boot falls back after the last try)"
    systemctl reboot
fi
exit 1
```

Only a counted boot reboots itself. A node running a blessed version whose bun is merely slow just reports the failure and stays up, because rebooting it would gain nothing.

The counted boot's budget (90 s now, 120 s back then) used to be measured with `date +%s`. A review before the Wyse lab, whose plan warns that second-hand Wyses may have flat RTC batteries, showed why that was wrong. A machine with a flat RTC battery boots with its clock behind, sometimes by days, and `systemd-timesyncd` corrects it with one step forward at its first sync. If that step landed while the check was waiting, the deadline was already in the past: a good update on a counted boot would report bun unhealthy, reboot, and after three tries fall back. The check now counts seconds since boot from `/proc/uptime`, which only goes forward. The test's stub `date` jumps a day on every call, and the new test fails against the old script.

The same flat battery matters to bun, whose gossip expects a node's clock to move forward across restarts. So bun now waits briefly for the first sync, in a unit of its own:

```ini
[Unit]
After=network-online.target systemd-timesyncd.service
Before=reliaburger.service

[Service]
Type=oneshot
RemainAfterExit=yes
ExecStart=-/usr/bin/timeout 30 /usr/lib/systemd/systemd-time-wait-sync
```

The obvious version would be `After=time-sync.target` on bun's unit, and we nearly wrote it. But systemd's own `systemd-time-wait-sync.service` has `TimeoutStartSec=infinity`: on a LAN with no NTP server, the target is never reached and bun never starts. So we bound the wait ourselves. The `-` in front of the command tells systemd that a non-zero exit, here `timeout`'s 124, isn't a failure. `RemainAfterExit=yes` makes the unit count as active once it has run, so bun's own restarts don't wait again. Thirty seconds plus the slowest healthy bun we'd measured then (23 s, on the lab's x86 nodes) left half of a counted boot's 120 s spare, and a unit test checks that sum. The Wyse changed both numbers, as we'll see below.

The good update rolled across all five lab nodes, followers first and the leader last. Each came back blessed about 20 s after its reboot, the cluster never dropped below five nodes alive, and Raft carried on (term 12, log index 964 to 1008).

Then the bad one. CI can build an image whose bun never starts (a `workflow_dispatch` input drops in a unit override with `ExecStart=/bin/false`), and we staged it on node-05. Three counted boots each ended with `bun not healthy after 300 s` and a reboot. The UKI ran out of tries at `+0-3`, systemd-boot picked the previous version by itself, and node-05 was healthy 7.6 s into that boot and back in the cluster. From the first try to the fallback took about 15 min 40 s, with no hands. Nearly all of that is the 300 s timeout, three times over, which told us where to tune: a counted boot now gets 120 s, since a healthy lab node answers in 8 to 23 s, and an ordinary boot keeps 300 s because nothing falls back from it. The Wyse will tell us whether 120 s is right for slow hardware. A unit test pins both limits down. The kernel publishes EFI variables as files under `/sys/firmware/efi/efivars`, and the check reads that directory from `BOOT_CHECK_EFIVARS` when it's set. So `image/tests/test_boot_check.py` can make a boot counted by creating one empty file, then check for the counted budget and a reboot, or for 300 s and none.

A test you run by hand proves something once. So CI now runs this one on every x86_64 lab build. The run builds a third image, two versions on, whose bun is broken. The breakage lives in a small tree, `image/tests/broken-bun`, which mkosi adds with a second `--extra-tree`, so this build and the dispatched broken one break bun in exactly the same way. Then `image/tests/os-update.sh --fallback` boots a one-node cluster on the lab build and runs `relish os upgrade` to the broken version, as an operator would. It reuses the update test's harness (the bridge, dnsmasq, the release server, the seeded VM) and differs only in what it waits for. Each boot prints a kernel banner on the serial console, so counting `Linux version` lines says which boot we're in: one before the update, three tries, one back. The test insisted on exactly three `bun not healthy after` lines and no healthy one on the broken version (two lines, for two tries, since [the second Wyse run](#the-second-wyse-run)). Then it waits for `relish os status` to say the rollout paused because the node booted the old version instead. The hand-run test never checked that part: bun noticing, on its own, that it isn't where it was sent.

The first green run (7 October, on the train) took 7 min 12 s from `relish os upgrade` to the paused rollout, staging and drain included. The kernel's own clocks show where it went. Each of the three tries reached `bun not healthy after 120 s` about 129 s into its boot, and the fallback boot had bun healthy after 12 s. So the fallback itself, from the reboot into the broken version to healthy on the old one, was a little under 7 minutes, and 6 of those were the boot check doing its job. That's inside the 10 minutes the Wyse has to show, on a VM that boots in 9 s. A Wyse that needs a minute to boot would spend about 3 more, which is why the hardware run, not this one, decides. At first the test only warned past 10 minutes, and a warning is easy to scroll past on a green run. Now it fails: if a VM that boots in 9 s can't fall back in time, the Wyse certainly won't, and we'd rather CI said so than the lab.

Then the hardware run decided. On the first Wyse 3040 lab run (20 November), the fallback worked by itself and took 10 min 28 s from the reboot to `bun healthy` on the old version. The S5 gate allows 10 minutes. The firmware counted the tries properly, `+3-0` to `+0-3`, so the mechanism was fine and the arithmetic wasn't. The journal showed where the time went: 41 s from the reboot to the first try's first log line, then three tries of about 3 min 5 s each, and 38 s on the old version to healthy. Of each try, 120 s was the boot check waiting out its whole budget, and about 65 s was the 3040 booting, rebooting and sitting in firmware. That 65 s is the hardware; we can't tune it. The budget we can.

How far down? The budget has two jobs that pull against each other. It has to be short, because a broken update pays it three times. It also has to be long enough that a *good* update booting slowly isn't rolled back, which is the worse mistake: the node would quietly go back to the old version and the rollout would pause on a release that was fine. The slowest healthy start we can predict is the 3040 on a LAN with no NTP server. bun waits the full 30 s for the clock and then starts, and the whole boot to healthy took 38 s on the 3040. So 68 s is the worst case we know of. 60 s would roll that node back. 90 s leaves it about 20 s spare and cuts each broken try by 30 s, which brings the 3040's fallback to about 9 minutes. Two tries instead of three would save more, but then one transient failure (a slow disk, a network that took its time) would roll back a good update, and we'd rather spend the minute.

```sh
if counted; then limit=90; else limit=300; fi
```

Two tests hold the trade-off in place, one per side. `test_time_wait.py` reads the budget out of the script and fails unless the 30 s clock wait plus the 3040's 38 s plus a 20 s margin fits inside it. `test_fallback_limit.py` models a Wyse fallback from the lab's timings, 41 s plus three tries of 65 s and the budget, plus 38 s, checks that the model reproduces the measured run to within 10 s at the old 120 s, and fails if the current budget would take it past 10 minutes. CI's VMs boot in 9 s and can't see this; the model is what stands in for the Wyse between hardware runs. It leaves about a minute spare, not much, so a slower unit or a slower kernel is something the lab's fallback step will tell us about first.

### The second Wyse run

The 0.3.2 lab (23 November) redid the fallback on the same hardware with the 90 s budget, and it took 11 min 38 s. Slower than the 10 min 28 s it was meant to improve on. The journal's boot list made the reason plain. Each try now took about 3 min 20 s: 46 s of reboot and firmware, 66 s from the kernel to the check's start, then the 90 s. The 66 s had been about 20 s on the first run's arithmetic. In between, 0.3.2 had added boot-log streaming, and `reliaburger-netlog` runs after `network-online.target` and before the units whose lines it forwards, the boot check among them. So every try now waited for `systemd-networkd-wait-online` (23 s on its own) and for the streamer before the check's clock even started.

The same lab showed the worse half of that ordering. During `relish os upgrade`, one Wyse rebooted into the new version with its network link down, no light on the switch port, and stayed that way for 20 minutes until we power-cycled it. The ordering was the first suspect: a check that waits for the network can't fail a boot whose network never comes up, and an update that broke networking would strand every node it reached. That was only half right, as we'll see.

So the check no longer waits for the network. Its unit has no `After=network-online.target`, and the streamer is no longer ordered before it. That alone wasn't enough, because of where the clock started. The budget had been "90 s from when the check starts", and the check now starts about 25 s earlier, before bun can possibly be up: bun still waits for the network and the clock. The honest measure is from the kernel's start, which `/proc/uptime` already gives us:

```sh
if counted; then limit=150; else limit=300; fi
if counted; then deadline=$limit; else deadline=$(( $(uptime_seconds) + limit )); fi
```

A counted boot has to be healthy 150 s into its life, however long the boot took to reach the check, and the loop always looks at bun at least once, so a check that starts late isn't failed unseen. Other boots keep 300 s from the check's start: on an unclaimed machine the check waits for prepare, maybe for hours, and a deadline measured from boot would be long gone by the time bun starts.

The arithmetic then forced a choice. The slowest healthy boot we know on the 3040 is about 134 s from the kernel: the network about 66 s in, the full 30 s clock wait on a LAN with no NTP server, then bun's 38 s. A broken try costs the budget plus about 46 s of firmware, and the reboot into the new version and the final boot back on the old one add about 107 s. With three tries, fitting in 10 minutes needs each one under about 118 s, below that slowest healthy boot. Something had to give: the margin for slow good updates, the clock wait, or a try. The maintainer took a try. Two tries of 150 s come to about 8 min 20 s on the 3040 and leave the slowest healthy boot 16 s, and one bad boot still doesn't roll a good update back. `test_fallback_limit.py` now models the Wyse from the 0.3.2 run's timings, and reproduces its 698 s with the old ordering before it checks the new one.

Passing the check changed too. On a counted boot it needs the node to have a global IPv4 address, not just bun answering. bun answers on `127.0.0.1`, so a version that broke the network but kept bun alive would have been blessed and kept: a node that's healthy to itself and unreachable to everyone else. An ordinary boot doesn't need the address, because nothing falls back from it, and an unplugged cable isn't the OS's fault. CI tests the case the Wyse hit: `os-update.sh --no-link` rolls a *good* update onto a VM and cuts its link through QEMU's monitor (`set_link n0 off`) the moment the kernel prints `reboot: Restarting system`. It wants two failed tries, the fallback, and, once the link is back, the rollout paused on it.

That test passed, and the Wyse still wasn't explained. Look again at the 0.3.2 boot with every wait written down. `systemd-networkd-wait-online` gives up after 120 s by default, and `network-online.target` only *wants* it, so the target is reached anyway. The streamer had `TimeoutStartSec=30`. The check had 90 s, then rebooted. Every wait on that boot had a bound, so the Wyse should have rebooted about four minutes in, link or no link. It sat there for 20. And its journal stopped 12 s after the boot started, on a machine that stayed up for 20 minutes. Something on that boot waited for ever, and it wasn't the network ordering.

What could? The check itself. It's `Type=oneshot`, and systemd turns `TimeoutStartSec=` off for oneshot units unless you set one. The script calls `ip`, `journalctl`, `lsblk` and `systemctl`, and any of them can block: a netlink dump waits for the kernel's network lock, which a wedged NIC driver can hold for good. A check stuck there never reaches its own `systemctl reboot`, `boot-complete.target` stays pending, and the try is never used up. The same goes for a check that's killed, or a reboot it asks for and doesn't get: the unit fails, the target fails with it, and the node stays up on the trial version until someone presses the power button. Which is what we did.

The fix leans on something systemd-boot already does. It takes a try off the entry (renaming `+2-0` to `+1-1`) *before* it starts the kernel, so any reset of a counted boot is a failed try, however it happens. All we need is for the machine to reset. So `reliaburger-boot-deadline.timer` fires 180 s after the kernel started (`OnBootSec=` counts from there, like the check's budget), and its service forces a reboot unless `boot-complete.target` is active by then:

```ini
[Unit]
ConditionPathExists=/sys/firmware/efi/efivars/LoaderBootCountPath-4a67b082-0a4c-41cf-b6c7-440b29bb8c4f

[Service]
Type=oneshot
StandardOutput=journal+console
ExecStart=/bin/sh -c 'systemctl is-active -q boot-complete.target && exit 0; echo "reliaburger: counted boot not complete 180 s after the kernel started, forcing a reboot (systemd-boot falls back after the last try)"; systemctl reboot --force || systemctl reboot --force --force'
```

The condition is the same EFI variable the check reads, so an ordinary boot never gets a deadline: an unclaimed machine can wait hours for its claim. `--force` skips stopping units one by one, since an orderly stop may be exactly what's stuck, but still kills every process, syncs and remounts the disks read-only. `--force --force` is the reset switch, for when even that's refused. There's no `$` in the command, because systemd expands `$NAME` in `ExecStart=` before the shell sees it, so the message spells out its 180 s and a test checks it matches the timer. The timer is enabled from `/usr/lib/systemd/system/timers.target.wants/`, like the `/etc` sync, so a node updated from an older image gets it on its first boot of the new one. 180 s leaves the check 30 s past its budget to report and reboot by itself, and on the Wyse model two hung tries still fall back in about 9 min 20 s.

`image/tests/hung-check.sh` boots the appliance with its link down from the first instruction (QEMU's `-S`, `set_link n0 off`, then `cont`) and a counted UKI on its ESP, and it injects the fault through a system credential: `systemd.unit-dropin.reliaburger-boot-check.service`, which `systemd-debug-generator` turns into a drop-in, makes the check `sleep infinity` on a counted boot. Run against the 0.3.4 image, the first try hung and the VM was still sitting there at the five-minute mark, its entry at `+1-1`: one try taken, and nothing to take the next. With the deadline passed in as credentials too, both tries rebooted 180.2 s after their kernels started, and the third boot began with the entry out of tries. That third boot taught us something. With no older version on the disk, systemd-boot boots the only entry it has even with no tries left, and counts that boot as well (`+0-3`), so the test stops the VM once the third kernel starts rather than watch it loop. On a real node the previous version's entry is there, and that's what systemd-boot picks instead. None of this proves what wedged the Wyse. It proves that whatever it was, the next one resets.

"On a real node the previous version's entry is there" holds until both versions are bad, or until the old entry is gone. Then the deadline, or the check's own reboot, turns one bad boot into a loop: every reboot boots the same exhausted entry, counts it again (`+0-4`, `+0-5`, …) and reboots three minutes later, for good. A node like that is no use to anyone, least of all to whoever has to find out what broke it. So a boot with no tries left now counts as what it is (#2581): the check says so on the console and in the journal, exits non-zero so `boot-complete.target` fails and systemd-bless-boot never marks the entry good, and nothing reboots.

Telling that boot apart was less obvious than it looks. Both the check and bun had read `LoaderBootCountPath` as "this entry has tries left", and it doesn't mean that. It means systemd-boot counted the boot. Its contents say more: efivarfs shows every variable as four bytes of attributes followed by the value, and this value is the entry's path in UTF-16, *after* systemd-boot renamed it. So the shell gets the name with `tail -c +5 | tr -d '\000'`. But `+0-` in the name isn't the answer either. Before the last of the two tries, `+1-1` becomes `+0-2`; the exhausted boot turns `+0-2` into `+0-3`. Only the tries done tell them apart, so the check compares them with the two tries an update gets, and a test holds that number to `TriesLeft=` in `10-uki.transfer`. A name it can't read counts as a try with tries left, because a reboot that falls back is the safe mistake.

The deadline needs the same judgement, and two copies of it would drift. So the deadline's service no longer carries its own shell line; it runs `boot-check deadline`, the check's script in a second mode. That also ends the `$` problem: in a script, the message can print the real uptime. bun reads the same variable in Rust, as an enum rather than the `bool` it was:

```rust
pub enum BootCount {
    Uncounted,
    Trial,
    OutOfTries,
}
```

`after_boot` matches on it, and the compiler made us decide what an exhausted boot of the update's target means instead of letting it slip through as `true`. It's a failed update: `OsUpdateState::Failed`, with a reason that says the version ran out of tries with nothing to fall back to, rather than `Rebooting`, which would have held the node on trial waiting for a blessing that never comes. `hung-check.sh --exhausted` boots a lone `+0-2` entry with the link down and no seed. The 0.3.4 image showed a third way to get it wrong: its check saw a machine waiting for its claim, passed, and systemd-bless-boot renamed the exhausted entry to `rb.efi`, a version that had failed both its tries now blessed as good. (A seeded node would have failed the check at 150 s and rebooted into the loop instead; the script tests cover that.) With this checkout's check and deadline passed in as credentials, the VM booted once, said it was out of tries at 5 s and again when the deadline fired at 180 s, and was still up at four minutes, its entry at `+0-3`.

A cold review of the change found the flaw in "compare with the two tries an update gets". The check runs on the version being booted, but the entry's tries were set by the `10-uki.transfer` of the version that *staged* it. 0.3.0, 0.3.1 and 0.3.2 gave three. A node on 0.3.2 that updates to 0.3.5 gets `+3-0`, and its third try reads `+0-3`: a real try, with 0.3.2's entry still on the ESP to fall back to. 0.3.5's check read `3 > 2` as out of tries, didn't reboot, and left the node up on a broken version for good. The reverse mistake was waiting for whichever image raises the number next: an exhausted entry would read as a try, and the loop would be back.

The question the check really asks is whether systemd-boot had a choice, so that's what it now looks at. systemd-boot sorts entries with no tries left after all the others, so it boots one only when nothing else is blessed or has tries left. A boot is out of tries when its own entry reads `+0-N` and the ESP's `EFI/Linux` holds no other entry that's blessed or still has tries. The number of tries any version gave doesn't come into it. We looked at `LoaderEntries` first, the EFI variable where systemd-boot lists every entry it found, since reading it needs no mounted ESP. In a QEMU boot it said `rb.efi` and `auto-reboot-to-firmware-setup` for an ESP that held `rb+0-3.efi`: systemd-boot strips the counter from the IDs it lists, which is exactly the part we need. So the check lists `/boot/EFI/Linux`, where `systemd-gpt-auto-generator` mounts the ESP, and bun does the same through a new `esp_entries` path in `SlotPaths`. An ESP it can't list counts as having another entry, the side that reboots. `test_boot_check.py` now has the 0.3.2 case, `+0-3` beside an old blessed entry, which must reboot, and an entry with more tries than this image gives, alone, which must not. `hung-check.sh --third-try` boots the first of those in QEMU: `rb+1-2.efi` and `old.efi`, a seeded check that fails, one reboot, then an uncounted boot of `old.efi`. The other modes gained `old.efi` too. Before, they ran with one entry, and under the new rule the last try of a lone entry is out of tries, as it should be, since a reboot would only boot it again.

The same review found a stale state. bun can save `Failed` for a target that the node then runs: the reboot command times out after sysupdate has already put the new UKI on the ESP, so the next reboot, whenever it comes, boots it. The update fails its check or passes it like any other, but `after_boot` only looked at `Rebooting`, so a `Failed` stayed `Failed` after a blessed boot. The leader reads a reported failure before it counts a node done, so `relish os resume` paused on it again every time. The fix is one match arm: a saved `Failed` whose target is running is judged like `Rebooting`, so a counted boot is on trial, a blessed one becomes `Idle`, and one out of tries stays failed. We could have cleared it in `begin` instead, when the leader directs the node to the version it already runs, but `begin` can't tell a blessed boot from an exhausted one, and only the second must stay failed:

```rust
OsUpdateState::Failed { target, .. } if running == Some(target.as_str()) => {
    after_boot(OsUpdateState::Rebooting { target }, running, count)
}
```

The `if` after the pattern is a *match guard*: the arm applies only when the pattern matches and the condition holds, otherwise matching carries on to the next arm, here the catch-all `other => other`. And `after_boot` calling itself is ordinary recursion, one level deep, so the rules for `Rebooting` live in one place.

The failure-before-done order has a limit worth stating. It's the leader that applies it, and the leader updates last. So during the 0.3.4 to 0.3.5 rollout, a 0.3.4 leader watches 0.3.5 nodes with its old order, and a node that boots the target out of tries, running it, healthy and off trial, counts as done. That needs a node with no fallback entry, which an ordinary update keeps, but it's why the design doc and the changelog say so.

That leaves the other mystery of the Wyse: a journal that stopped 12 s into a 20-minute boot (#2583). We can't make the Wyse hang on demand, but `hung-check.sh --journal` gets close. It hangs the first try as before, runs a heartbeat that writes `hung-check: alive <uptime>` to the journal and the console every 5 s, and resets the VM through QEMU's monitor (`system_reset`) 90 s in, which is what a power button does. On the next boot a unit prints the last heartbeat the previous boot's journal kept, `journalctl -b -1 -t heartbeat`. On the 0.3.4 image, the console's last heartbeat was at 80 s and the journal's at 35 s. Three quarters of a minute, gone, on a machine that was up the whole time.

The cause is in how journald writes. It doesn't `write()` each line: it maps its files into memory and changes the pages, and it only calls `fsync()` when `SyncIntervalSec=` has passed since a write, 5 minutes by default, or at once for a line of priority `crit` or worse. Until then a line is a dirty page in the kernel's cache, and when it reaches the disk is up to the kernel's writeback and, on our Btrfs data partition, the next transaction commit. Nothing about that is wrong for a desktop. It's wrong for a boot whose last minute is the evidence. The journal was already persistent (`Storage=auto` with `/var/log/journal` there), and `systemd-journal-flush` had already moved the early boot from `/run` to the disk, since the 35 s survived, so the smallest change is one line in the image's journald drop-in: `SyncIntervalSec=10s`. journald only syncs after it has written something, so a quiet node doesn't pay for it; a busy one pays at most one `fsync` every 10 s. The review asked whether a cluster node is ever quiet, since bun's stderr, timesyncd and the kernel all go to the journal, and suggested keeping the 10 s only until `boot-complete.target`, when the evidence stops mattering. We measured before deciding. A one-node cluster booted from a create seed in QEMU, left to settle for two minutes, then watched for ten: its journal took one line, the measuring script's own, so journald synced once whichever setting it had. The disk took 1,044 writes with the default and 1,078 with 10 s, 13.4 MB against 13.9 MB, which is noise beside whatever else writes 13 MB in ten minutes. So the line stays as it is, for the whole boot. A node that logs more will pay more, at most 8,640 syncs a day, and the Wyse lab can count those on real eMMC. With it, the same test kept the heartbeat at 70 s of 80, and passed (it allowed 15 s then). It runs with `--from-checkout`, which hands the checkout's drop-in to the old image's journald through a credential and an `ExecStartPre=` that copies it into `/run/systemd/journald.conf.d/`, where the same file name overrides the one in `/usr`.

It passed on x86-64 in CI as well, four times in a row, losing 10 s each time. The fifth run lost 20 s and failed. One bad run in five could have been bad luck, so we asked the VM what it was doing. A probe unit printed, every half second and straight to the console so the journal never saw it, the disk's count of completed writes (`/sys/block/vda/stat`), the kernel's `Dirty:` figure, and one byte of the journal file: its header's state, which journald sets to offline after each sync and back to online with the next line. Over the 90 s, journald took the file offline once, 14 s in, and never again. The disk took writes at about 37, 46, 68, 72 and 76 s, and nothing in between, while heartbeats kept landing every 5 s. So the 10 s setting had done nothing at all. Every pass had been the kernel's writeback and Btrfs's 30 s commit happening to come round shortly before the reset, and the failure was the same commit coming round a little earlier.

Why does a timer that's set to fire never fire? It does fire; journald throws the work away. Reading the source of the systemd we ship (259) shows how. When the timer comes due, journald doesn't call `fsync()` itself: it starts a thread to do it, so that a slow disk doesn't stall logging, and goes back to its event loop. The next line journald writes first marks the file online again, and if the thread hasn't got going yet, that cancels it: the thread wakes up, sees it's been cancelled, and exits without syncing. Normally that's a few microseconds of bad luck. Two details of systemd's event loop (sd-event) make it the usual case. A timer asked for "in 10 s" may fire anywhere in the 250 ms after that, wherever the system's other timers can share a wake-up. And once its earliest time has passed, any wake-up counts: a line arriving inside the window wakes journald, the event loop finds the timer due too, runs the sync first because journald gave it a higher priority, and then the line, which cancels the thread before a CPU has picked it up. The heartbeat is the worst case: a line every 5 s and a sync 10 s after a line means the line two beats later lands 6 ms into that window, every time. But a boot that logs steadily, which is every boot, hands journald the same pile-up often enough.

A smaller `SyncIntervalSec=` would only lose the race more often, so the fix asks journald for the sync another way. journald also syncs on the signal `SIGRTMIN+1`, and it handles that signal at a lower priority than lines, so by the time it gets to the signal every line already queued is in the file, and only a line arriving in the next instant can cancel the thread. A new script, `journal-sync`, sends that signal every second (`systemctl kill --kill-whom=main --signal=SIGRTMIN+1 systemd-journald.service`), from the moment `systemd-journal-flush` has put the journal on the disk until the boot check's unit is `active` or `failed`, then once more for the check's last lines, and stops. A check that never returns keeps it going, which is the point: that's the boot whose journal matters. `journalctl --sync` would have been the obvious tool, since it waits for the `fsync()` itself, but journald logs every such request at info, and the kernel prints those on the console, once a second, on the screen an operator reads. It ends on the check's result rather than on `boot-complete.target` because only a counted boot pulls that target in; on every other boot it never comes. After the check, journald's own 10 s timer is all there is, which works on a quiet node (a line, then silence, and the timer fires alone) and loses the same race on a busy one, so there a reset can cost up to a Btrfs commit, about 30 s.

The test changed with it. Its heartbeat now beats every second, and it allows 3 s between the console's last and the journal's: a second between syncs, a second more when journald drops one, and one for a reset that lands during the next `fsync`. On the 0.3.5 image from the failing run, with the checkout's script handed in through `--from-checkout`, the probe saw the file go offline and the disk take a write every second, and the journal kept the heartbeat at 83 s of 84. Without the script, the same image went offline once, at 14 s, and still passed, because a commit happened to land at 85 s. So a single pass doesn't prove the fix; the probe did. The test catches the old behaviour only when the commit misses the last 3 s before the reset, roughly nine times in ten.

What the VM doesn't explain is why the Wyse lost 20 minutes rather than one: something there kept even the kernel's writeback off the eMMC. The next stuck boot in the lab should tell us, because this time it ought to leave its record behind.

A record of what, though? The boot that started all this had no link, and a journal kept to the second would still have said only that networkd brought `enp1s0` up and then nothing: no "Gained carrier", no address. Nothing on a node wrote down what the NIC looked like, and a link that never comes up writes no lines of its own. We couldn't make it fail again either. Ten warm reboots of one unit in the 5 December lab all came back, and #2245's own record says one in five that night. So the useful thing to build was a witness. `reliaburger-link-check` runs after systemd-networkd on every boot and says when a wired NIC got its carrier, `link up on enp1s0 (r8169), 34 s after the kernel started`, which turns every lab reboot into a data point for free. If no wired NIC has one a minute in, it writes down what the kernel sees: the driver, the PCI address, operstate, carrier, speed, the PCI power state, the PHY's driver, `ip -d -s link`, and the kernel's lines that name the driver or say `AER:`.

Then it tries two things, in an order chosen to tell the layers apart rather than to be clever. First `ip link set down` and `up`, which restarts the PHY's autonegotiation, much as replugging does. On wyse-1 the replug didn't help, so we don't expect much, but it's 15 s and it rules out the cheap answer. Then it unbinds and rebinds each NIC's driver, by writing the PCI address into `/sys/bus/pci/drivers/r8169/unbind` and then `bind`. That's as close as software gets to the cold boot's probe that fixed wyse-1: the driver resets the chip and brings the PHY up from scratch. Whichever step brings the link back goes in the journal, and if neither does, the script logs the state again and says that a power cycle is the only remedy we know. Three outcomes, three layers: the link, the driver's state, or something below the driver that only losing power clears.

It only acts when *no* wired NIC has a link, so a mini PC with a cable in one of its two ports is left alone, and a node it does act on is offline already, with nothing to lose. It's `Type=exec`, not `oneshot`, because `multi-user.target` waits for a oneshot to finish and this one can take two minutes; nothing is ordered after it, and its `ExecStart=-` means a failure never fails the boot. The timings fit inside the boot deadline: the whole sequence takes under 110 s from networkd's start, so on a node whose networkd starts in the first minute it ends before the deadline's 180 s, and a counted boot whose link a rebind brought back can still pass its check. The tests follow netlog's pattern: a stand-in sysfs in a temporary directory, with stub `ip`, `dmesg` and `sleep`, where the `sleep` stub plays the hardware and raises the carrier after so many seconds, or after a down and up, or once something has been written to the driver's `bind` file. A boot of the Ubuntu 26.04 cloud image in QEMU on a Mac, with an e1000e whose link was set off through the monitor before the guest started, checked the parts a stub can't: the real `unbind` and `bind` succeeded, the interface came back under the same name, networkd configured it again, and with the link set on during the rebind window the journal said `link up on enp0s1 (e1000e) after binding its driver again, 84 s after the kernel started`, still there in `journalctl -b -1` after the next reboot. Which of the three it will say on a Wyse is for the lab.

With all that in place, we went back to #2143's number and asked where the 10 minutes go now. Two lab runs give us the 3040's pieces. From `systemctl reboot` to the broken version's kernel: 41 s on the first run, 49 s on the second. From a try's reboot to the next kernel, shutdown and firmware: about 46 s. The fallback boot, kernel to `bun healthy`: 38 s, then 58 s. Everything else is the budget, and the budget now counts from the kernel, so a slow boot can't stretch a failed try. Take the slower run's number for each piece and two tries come to 49 + 2 × (150 + 46) + 58 = 499 s. The check looks at bun every few seconds, so its last look can end up to 6 s past 150, which makes 511 s, 8 min 31 s. On the 0.3.2 run's 698 s, the three checks themselves were 270 s, the boots in front of them 198 s, the firmware and reboots 187 s and the fallback boot 58 s. Two of those four are gone: the third try, and the boot in front of each check.

`test_fallback_limit.py` already held this arithmetic. It now keeps each piece as its own constant from the lab record, checks that the model gives back *both* runs (634 s against 628 s measured, and 713 s against 698 s), checks that it uses the slower run's value for each boot, and fails unless a broken update falls back with a minute to spare, 540 s, not just inside 600. The minute isn't arbitrary. The budget bounds the tries, so only the boots outside it can come in slower than modelled, 199 s of them, and between the two runs the same boot differed by up to 20 s. A minute is about 30 % of those 199 s.

That left the cheap ways to win time on the list, and none of them was worth taking. One try would save about 3 minutes and roll back a good update over one slow disk. A shorter budget eats into the 16 s the slowest healthy boot has left. Failing fast when bun exits does nothing for the broken build we test with, whose bun never exits; and bun is `Restart=always`, so "exited" would really mean "restarted N times", which a good bun can do on its first start. Skipping the network wait on the fallback boot would help only if the *old* version skipped it, and the old version's units are whatever it shipped with.

What the model didn't have was a reason to believe its 46 s. That was measured on a broken bun that's `sleep infinity`, which dies the moment it's asked. Between the check saying "rebooting" and the kernel restarting, though, a whole shutdown happens, and nothing bounds it. Once a shutdown starts, systemd stops the deadline's timer along with everything else (timers have `Conflicts=shutdown.target` by default), so the deadline can't step in. An orderly reboot then stops each unit in turn, each with its own stop timeout: bun's 30 s, everyone else's default 90 s. `hung-check.sh --failing` shows it. It fails both tries through the check itself, on a node that looks seeded (an empty `node.toml`, so the check waits for a bun that never answers), with one extra unit whose shell ignores SIGTERM, as a broken release's process might. On the 0.3.4 image, each try said "counted boot failed, rebooting" at 150 s, and the kernel restarted at 240 s. Ninety seconds a try, three more minutes on the Wyse, and the fallback over 10 minutes.

Measuring that gap needed care too. The test first took it from the kernel's "reboot: Restarting system" line, and one December run failed with both tries rebooted within a second: the reset had come before the console printed the second try's line. The kernel's last words before a reset don't always reach the serial port. So `image/tests/boot_console.py` now takes the last line each try's boot printed, whatever it is. A shutdown held up for 90 s still shows, because systemd-shutdown prints its "Sending SIGKILL" line 90 s after the failure.

The first fix we wrote was the deadline's own `systemctl reboot --force`, which skips stopping the units. The same test, with the check from the checkout: 150 s, then 240 s again. `--force` hands over to `systemd-shutdown`, which sends SIGTERM to every process left and then waits for them, for the manager's default stop timeout, 90 s, before it sends SIGKILL. The deadline had the same hole and nobody had noticed, because the process it was written for, a check stuck in a system call, dies on SIGKILL anyway. So both now do what a power button does, minus the risk: `sync`, then `systemctl reboot --force --force`, which calls the `reboot()` system call from systemctl itself with no shutdown at all. The `sync` writes every dirty page to the disk first, the journal's included, and Btrfs commits on it. That leaves a reboot no gentler than a power cut, on a version that has already failed. We first wrote that the node survives a power cut anyway, and the review was right to ask what backs that. bun's Raft log is fsynced on every append, so we know of nothing a reset loses. But our power-cut harnesses cut a one-node quickstart in a Lima VM and the exporter, lease and backup storage, not an appliance's Btrfs on eMMC or a council losing a voter mid-commit. That's for the three-Wyse smart-plug run (#2067).

The review also asked what happens if `sync` itself never returns. The deadline exists for a boot stuck in a call that doesn't return, and a stuck disk, a broken version's mmc driver or a wedged Btrfs, is exactly that. A process waiting for writeback sleeps in the kernel where no signal reaches it, so `timeout 10 sync` wouldn't do: `timeout` kills its child and then waits for it to go, which it never does. systemctl syncs too, before `reboot()`, and has no option to skip it. So each step now runs in the background and gets 10 s to leave a file in `/run` saying it returned, and after both the check writes `b` to `/proc/sysrq-trigger`, which restarts the kernel at once and syncs nothing. Root can always write that file, whatever `kernel.sysrq` allows from the keyboard; the image's is Ubuntu's 176, which includes reboot. A shell can't time out a process it can't kill, but it can stop waiting for one. The script tests use a stub `sync` that execs `sleep` and never returns, and they run the script with its output going to files rather than pipes, because a process left running in the background holds a pipe open and the test would wait for it. They also point the check at a stand-in for `/proc/sysrq-trigger` and refuse to run without one: the real file would reboot the machine running the tests. With that, the test's gap went from 90 s to under a tenth of a second, and `test_boot_check.py` checks the order of the two calls with stubs that log to the same file.

None of this is a Wyse measurement. The lab's fallback step times the real thing, two tries, each giving up about 150 s after its kernel, and the model says 8 min 31 s.

Every one of those reboots, the check's, the deadline's and the sysrq fallback, needs something still running to ask for it. A kernel that hangs, or a PID 1 stuck so that no timer fires, leaves nobody to ask, and the try is never used up (#2582). That's the job of a hardware watchdog: a timer on the board that resets the machine unless software keeps pinging it. systemd will do the pinging; `RuntimeWatchdogSec=` in a `system.conf.d` drop-in arms it, and PID 1 pings at half the timeout. Picking the value is the same arithmetic as before. A hang a moment before the 180 s deadline resets the machine a whole timeout later than the deadline would have, so two such tries add twice the timeout to the 9 min 19 s of two hung tries. 20 s gives about 9 min 59 s, inside the 10 minutes; 30 s wouldn't be. `test_watchdog.py` takes the deadline from the timer and the model from `test_fallback_limit.py`, so changing any of the three re-checks the sum. `RebootWatchdogSec=` is the same idea for the last phase of an orderly reboot, which systemd bounds at 10 minutes by default; 2 minutes covers `systemd-shutdown`'s 90 s wait for processes plus the unmounts and the sync.

The first boot with the drop-in had no watchdog at all. QEMU's 6300ESB was on the PCI bus, `i6300esb.ko` was in the image, and nothing loaded it: Ubuntu's kernel package ships `blacklist_linux_<kernel>.conf`, which blacklists every watchdog driver, on the theory that a watchdog should only run when a daemon is there to feed it. A `modules-load.d` file naming the driver was the obvious fix and didn't work either: the unit tests passed, the VM booted, `systemd-modules-load` succeeded, and still no device. It loads with libkmod's `KMOD_PROBE_APPLY_BLACKLIST`, so it skips a blacklisted module as quietly as udev does. A blacklist can't be undone from another file, so `mkosi.finalize` now deletes the two lines we want, `iTCO_wdt` for the 3040 and `i6300esb` for QEMU, from Ubuntu's file at build time. `/usr` is read-only and only an update replaces it, with the same step run on the new kernel, so the edit can't drift. With the lines gone, udev loads each driver when its hardware is there, which also means a machine without it loads nothing.

That leaves an ordering question: udev loads the driver seconds after PID 1 has read `system.conf` and found no `/dev/watchdog0`. systemd's manual says nothing about a device that turns up later. The test answers it. `watchdog-check.sh --from-checkout` runs against an image built before this change, so it can't put the drop-in in `/usr`; a unit copies it into `/run/systemd/system.conf.d/` and re-executes PID 1, then restarts udevd with a blacklist the checkout's `mkosi.finalize` edited (udevd reads the blacklist when it starts, and `udevadm control --reload` doesn't make it read it again) and triggers the PCI bus. The device appears only after PID 1 has its settings, as on a real boot, and PID 1 logs `Using hardware watchdog /dev/watchdog0: 'i6300ESB timer'` and `Watchdog running with a hardware timeout of 20s` on its own. `--no-device` boots without the 6300ESB: the settings are there, PID 1 logs nothing above debug, and the VM is still on its first boot a minute later, which is the manual's "no effect if a hardware watchdog is not available". `--hang` is the real test. The brief was to freeze PID 1 with SIGSTOP, but the kernel never delivers SIGSTOP to init, so nothing would happen; a crashed kernel is the same thing from the watchdog's side, since nobody pings. A unit sets `kernel.panic=0`, so the kernel halts instead of rebooting itself, and writes `c` to `/proc/sysrq-trigger`. On a Mac the next kernel started 24 s later: the 20 s timeout, plus QEMU's 6300ESB counting in two stages and the firmware.

What QEMU can't say is whether the 3040 will do the same. `iTCO_wdt` binds to a device `lpc_ich` creates for the Atom's chipset, and some firmware sets a `NO_REBOOT` bit the driver can't clear, in which case it says so and gives up. The Wyse lab checks it.

Moving the check had one side effect on streaming. `reliaburger-netlog` makes the boot units log to the kernel through runtime drop-ins, and a drop-in only reaches a unit when it next starts. The check is already running when the streamer gets there, so it now looks for its own drop-in and, once it's there, writes its lines to `/dev/kmsg` itself, prefixed `reliaburger-boot-check:`. The kernel puts each on the screen once and netconsole sends it, so `relish machines logs` still shows every try.

How the build is broken matters too, and the first way hid a bug. It used to be a unit override, `ExecStart=/bin/false`, so bun's launcher never ran. A real bad release breaks differently: its bun starts, says it's newer, and never answers. The launcher installs a bun from the image only when it's newer than the active one, so that no OS update can undo a bun upgrade, and that rule was the bug. Three failed tries, the fallback to the old OS, and its launcher saw a "newer" bun already active and left it. The fallback boot isn't counted, so nothing rebooted it again: a node with a dead bun and no way in. The review of the 0.3.0 train found it by reading the code.

Now the broken tree is a real binary, a shell script that answers `--version` with `999.0.0-broken` and otherwise sleeps, and the launcher keeps a one-line record, `image-installed`: which OS version installed the active bun. A boot of an *older* OS, with that bun still active, is a fallback, and puts this image's own bun back. A bun the operator upgraded to since doesn't match the record and stays. `image/tests/test_start.py` walks the launcher through first boot, updates, an operator upgrade and the fallback, and the CI fallback test now fails without the fix, because the old OS never gets healthy.

Building the broken version in the same run matters more than it looks. The first runbook staged a broken build from a *second* CI run. Each run signed with its own throwaway key then, and a lab fleet trusted only its own run's (until [one key for every lab run](#one-key-for-every-lab-run)), so `relish os upgrade` could never reach that build, and `os-stage` had to be handed the other run's public key. Worse, lab versions are `<week>.<run number>`, so a broken run numbered one after the lab build carried the same version as the lab build's next one. Two runs, two keys, one collision. One run with three versions (the build, the next one, and the broken one, all under one key) has none of that, and the Wyse lab now stages the very version CI tested.

### bun's own upgrades

Chapter 14's self-upgrade writes `bun-vX.Y.Z` beside the running binary and moves a `bun` symlink. On the appliance, bun lived in `/usr`, which is read-only. The lab's `relish upgrade start --binary` reached every node and was refused, correctly, for lack of an operator countersignature. But the attempt exposed a second problem waiting behind the first: even a properly countersigned binary would have had nowhere to go.

So bun now runs from `/var/lib/reliaburger/bin`, on the writable partition, and a small launcher decides which bun that is:

```sh
bin=/var/lib/reliaburger/bin
image=/usr/lib/reliaburger/bin/bun

version() { "$1" --version 2>/dev/null | awk '{ print $2 }'; }

install -d -m 0755 "$bin"
image_version=$(version "$image")
active_version=
[ -x "$bin/bun" ] && active_version=$(version "$bin/bun")
if [ -z "$active_version" ] \
    || [ "$(printf '%s\n%s\n' "$active_version" "$image_version" | sort -V | tail -n 1)" != "$active_version" ]; then
    # First boot, or the image brought a newer bun than the active one.
    install -m 0755 "$image" "$bin/.bun-v$image_version.tmp"
    mv -f "$bin/.bun-v$image_version.tmp" "$bin/bun-v$image_version"
    ln -sfn "bun-v$image_version" "$bin/.bun.tmp"
    mv -Tf "$bin/.bun.tmp" "$bin/bun"
    …
fi
```

`sort -V` sorts version numbers numerically, so the condition reads "the image's bun is strictly newer than the active one". The copy uses the same two-step as Chapter 14's `BinaryStore`: write a hidden temporary file, rename it into place, then build a new symlink and rename that over the old one. `mv -T` makes `mv` replace `bun` itself rather than treat it as a directory to move into, so the swap is a single atomic rename. The upshot: an OS update can't downgrade a bun that upgraded itself, and a bun upgrade can't be undone by the next OS image. We tested five cases on Linux with stand-in binaries (first boot, same version, newer image, older image, and a bun that upgraded itself past the image), and the second rolling update, to 2026.40.30, moved bun onto `/var` on every node.

The unit that runs the launcher, `reliaburger.service`, copies the quickstart unit's restart and kill policy, and until the 0.3.0 review it missed one line. `OOMScoreAdjust=-900` (Chapter 17 tells its story) tells the kernel to kill bun's workloads, which bun starts at +500, before bun itself when the machine runs out of memory. Without it the appliance's bun ran at 0, the only node type where it did. `image/tests/test_bun_unit.py` now reads the unit and checks the score and the restart policy.

We later ran both directions with real releases. An image carrying bun 0.1.1, updated to a newer image carrying 0.1.0, kept running 0.1.1, exactly as the launcher promises. And `relish upgrade` from 0.1.0 to 0.1.1 was refused, as Chapter 14's compatibility rules say it must be: the state format moved from 44 to 46 between them, so the run paused on the first node and no node moved. A rolling bun upgrade that actually swaps a binary on the appliance waits for two releases that share their formats, and so far every release has changed them.

#### The operator key the lab forgot

There was a second reason the lab's `relish upgrade start --binary` answered 409, and it outlived the fix above. A cluster bun upgrade needs two signatures: the release key's, which comes with the binary, and the operator's, checked against each node's `[upgrades] external_signing_key` (Chapter 14). `relish machines claim --create` had a flag for that key all along, `--external-signing-key`, which puts it in every node's seed. The lab's claim just never passed it, so every Wyse refused every upgrade, correctly ([#3101](https://github.com/reliaburger/reliaburger/issues/3101)).

The tempting fix was the one we'd just made for OS updates: bake a lab key into lab images and have the claim trust it. We didn't, because the two keys mean different things. The OS key says "CI built this image", and CI holds it. The external key says "the person running this cluster wants this binary", and the whole point of it is that the release pipeline *can't* produce it. A key that every pull request's workflow can read would make the second signature a copy of the first. So the lab's runner, `run-lab.sh`, makes an operator key on the Mac on the first claim (`relish dev keygen`), keeps it beside the cluster's directory in the lab folder, and passes its public half to the claim. `countersign-bun.sh` signs a release's bun with it, and `relish upgrade start --binary … --sig …` does the rest. Nothing in an image, a workflow or a release changes, so there's nothing new for a release image to trust.

Writing the test for that turned up a real gap. A machine added later, with `relish machines claim` and no `--create`, got a seed with no key, because `add_with` passed `&None` where `create` passed the key. The cluster directory's `fleet.json` didn't record it, so there was nothing else to pass. A node like that refuses every cluster upgrade, and `relish upgrade start` refuses the whole run up front, naming it. Now `Fleet` keeps the key:

```rust
/// The operator key cluster bun upgrades are countersigned with, as the
/// cluster was created with (`--external-signing-key`), so machines
/// added later trust it too (#3101).
#[serde(default)]
pub external_signing_key: Option<String>,
```

and `seed_config` reads it from `self` instead of taking it as a parameter, so no caller can forget it again. serde already reads a missing `Option` field as `None`, so a `fleet.json` written before the field existed still loads; `#[serde(default)]` says so out loud, as on `council_size` beside it. That isn't a compatibility promise, which nothing makes before 1.0: `fleet.json` is the operator's own file, and a directory from last week shouldn't stop `relish machines claim` working. A unit test checks every seed `create` writes, and the `relish image seed` test in `tests/suite` now creates its cluster with a key and checks the added machine's seed carries it.

### Rolling it across the fleet

Updating one node is a script. Updating a cluster is a little distributed system of its own, and Chapter 14 already built one: the rolling bun upgrade, where the leader walks the nodes and keeps the walk in Raft so a leader change is a resume, not a restart. The OS rollout copies its shape but not its code, because the two differ in what matters. A bun swap takes a second and keeps the containers running; an OS update reboots the machine, so the node's workloads have to go somewhere first. And a bun upgrade's progress is a version number, while an OS update can come back on the *old* version, on purpose, because systemd-boot fell back.

The rollout is one record in Raft, `DesiredState::os_rollout`, holding the target, each node's phase and when it entered it:

```rust
pub enum OsNodePhase {
    Pending,
    Draining,
    Updating,
    Done,
    Skipped,
    Failed { reason: String },
}
```

The leader runs a loop every five seconds, and the loop calls one pure function, `step`, which looks at the record, asks the nodes what they're doing through a trait, and returns the next record. Pure apart from the trait, it's tested like `next_step` earlier in this chapter: a table of situations and what should come out. One node at a time, workers first, council members only while the council can lose a voter and keep its majority, and the leader last.

`Draining` is the new part. While a node is draining or updating, the scheduler's cache marks it not ready, exactly as Chapter 14's upgrade cordon does, so on its next pass the scheduler moves that node's replicas elsewhere. The leader waits until no movable replica is placed there, or five minutes, whichever comes first. Replicas of apps with a managed volume don't move: their data is on that disk, so they wait for the node, as they would through any reboot.

That was 0.3.0's drain, and the Wyse lab measured what it cost: an app with two replicas per node dropped to half of them for about 17 seconds on every node, because "not ready" moves replicas the way a dead node's are moved, stop here and start there at once. And five minutes was a guess that rebooted the node under whatever hadn't moved yet. 0.4.1 replaced both (#661). The rollout now drains each node through the same drain `relish drain` starts, which starts the replacement before it stops the old replica, and it waits for that drain to finish rather than for a clock. [Moving Day](20-moving-day.md#the-os-rollout-waits-on-the-drain) tells that part.

An app that bind-mounts a host path (a volume with a `source`) waits too, though that took a bug report to get right (#2120). `undrained`, the function (since replaced by the drain's own status) that tells the leader which nodes still hold movable replicas, filtered on `has_managed_volume` alone, so it counted a host-path app as movable, and the scheduler agreed: a cordoned node is not ready, and a replica on a node that isn't ready moves. The app was started on another node, away from whatever it kept under its host path. The fix has two halves that have to agree. `undrained` now asks `stays_through_os_rollout`, which is true for a managed volume or a host path, and the scheduler's `Liveness::keeps` keeps a host-path replica on any node the OS rollout is draining or updating, through the reboot as well, when the node drops out of gossip for a minute. Leave out the second half and the leader stops waiting for the app but the scheduler moves it anyway.

Why only during an OS rollout, when a managed volume stays put through anything short of decommissioning? Because a managed volume is always on the node's disk, and a host path needn't be: it can be an NFS mount every node shares, and then moving the app when its node dies is exactly right. During an OS rollout we know the node is coming back in a minute or two, so waiting costs little whichever kind of path it is.

The same review found the cordon was invisible (#2119). `relish nodes` and `relish status` read each node's `cordoned` flag from the leader's capacity view, and `capacity_from_reports` set it from the bun upgrade alone, so a node the OS rollout was draining looked like any other healthy node that, for no stated reason, got no new work. Now the leader asks both rollouts, and records which one holds the node:

```rust
pub enum Cordon {
    Upgrade,
    OsRollout,
}
```

`NodeCapacity` keeps its `cordoned` flag and gains `cordoned_by: Option<Cordon>`, which `serde` writes as `"upgrade"`, `"os_rollout"` or `null`. `relish nodes` prints a line under its table (`node-2 is cordoned by the OS rollout: it takes no new work (relish os status)`), and `relish status` counts the two kinds apart: `1 cordoned by the OS rollout`. Why an enum and not a second `bool`, say `os_rollout_cordoned`? Two flags allow "cordoned by both", which never happens, and a third cordon would need a third flag; an `Option` of an enum holds exactly one owner or none, and a `match` on it has to handle every owner. `cordoned` stays for the scripts that already read it, always equal to `cordoned_by.is_some()`. The new fields carry `#[serde(default)]`, so a node that reads a leader's answer from before the change gets `None` and zeros rather than an error.

"A third cordon would need a third flag" turned out to be the real problem, and the enum only moved it. In 0.4.1 (#2106) the council keeps one cordon record, and the rollout's cordon became a mark in it, written by the state machine in each `OsRolloutStart`, `OsRolloutUpdate` and `OsRolloutClear` entry. A node can now hold several reasons at once, so `cordoned_by` became a list of every reason with who set it. The rollout's is one of the reasons that move work, which is what its drain needs ([Moving Day](20-moving-day.md#two-questions-every-reason-answers)).

Then the leader posts the directive, and the node takes over. It fetches the release's `SHA256SUMS` and signature from the GitHub release named after the version, checks the signature, streams each file to disk while hashing it, and hands the directory to sysupdate, exactly as `os-stage` did. Which key does it check against? The release keys compiled into bun, *and* the key in `/usr/lib/reliaburger/os-signing-key.pub.pem` in its own image. dm-verity guards that file like every other byte of `/usr`, so an image vouches for its successors. A published image carries the release key; a CI lab build carries the lab key, which is what lets CI, and the Wyse lab, test a real update between two lab builds.

There's one thing the signature doesn't say: which machine the release is for. The x86_64 and aarch64 builds name their files the same, and the architecture lives only in the download URL (`os-2026.42.0-x86_64/`). Put the aarch64 files under the x86_64 URL, by a publishing slip or on purpose, and every check passes: right key, right hashes. The node then reboots into a UKI its firmware can't run, burns both tries and falls back, ten minutes of downtime for a release everything said was fine. So, once the UKI's hash checks out, the node reads its first 4 KiB and asks the file itself. A UKI is a PE image, the format Windows uses for `.exe` files: it starts `MZ`, holds the offset of the real header at byte 0x3c, and that header is `PE\0\0` followed by a two-byte machine type, 0x8664 for x86_64 and 0xAA64 for aarch64. `pe_architecture` reads those few bytes:

```rust
let offset = head.get(0x3c..0x40).ok_or_else(truncated)?;
let offset = u32::from_le_bytes([offset[0], offset[1], offset[2], offset[3]]) as usize;
let header = offset
    .checked_add(6)
    .and_then(|end| head.get(offset..end))
    .ok_or_else(truncated)?;
```

Two Rust habits keep a hostile file from crashing it. Indexing a slice with `head[0x3c..0x40]` panics when the file is shorter; `head.get(0x3c..0x40)` returns an `Option` instead, `None` when the range runs off the end, and `ok_or_else` turns that into our error. And the offset comes from the file, so `offset + 6` could overflow on a 32-bit build; `checked_add` returns `None` rather than wrapping. `u32::from_le_bytes` is C's "cast the bytes to a little-endian `uint32_t`" without the cast: it takes exactly four bytes by value, so there's no alignment or aliasing question to get wrong. A UKI built for another machine ends the update as `Failed` with `the release's UKI is for aarch64, this node is x86_64`, before sysupdate touches the spare slot.

The other fix would bind the architecture into what's signed: the leader could pass the channel's per-architecture `sums_sha256` in the directive. That changes the cluster's wire format, and the PE check closes the hole without one, so it waits.

And none of it may wait for ever. The first version built its HTTP client with no timeouts at all (the shared builder leaves them to the caller, on purpose) and ran `systemd-sysupdate` with no deadline. Picture a CDN connection that stops sending halfway through the 500 MB `/usr` image without closing: `stream.next().await` never returns, the node sits in `Staging`, and it answers every retry from the leader with "in progress". After 45 minutes the rollout pauses, `resume` re-sends the directive, the node says "in progress" again, and only restarting bun gets it out. So every wait now has a bound. The client gets a 30 s connect timeout and reqwest's `read_timeout`, which is an *idle* timeout between reads rather than a total, because a gigabyte over a slow link legitimately takes many minutes. On top of that each chunk is awaited through `tokio::time::timeout`, so the bound holds whatever the client does:

```rust
match tokio::time::timeout(idle, stream.next()).await {
    Err(_) => Err(format!("{url}: download stalled for {} s", idle.as_secs_f32())),
    Ok(None) => Ok(None),
    Ok(Some(chunk)) => chunk.map(Some).map_err(|e| /* ... */),
}
```

Is that 60 s since the last byte, or since the download began? The 0.3.5 Wyse lab asked (#2418): `download stalled for 60 s` showed in `relish os list` about 10 s after we froze the HTTP server, and 16 s after the node had started fetching the file, which fits neither. reqwest's `ReadTimeoutBody` resets its sleep after every frame it reads, and our `timeout` is a fresh one for each `stream.next()`, so on paper it's time without a byte. A test now holds it to that: a server sends a kilobyte every 300 ms for 2.1 s, then goes quiet, against a 1 s idle timeout. A timer counting from the start would fire mid-trickle; the download read all eight chunks and was called stalled 3.2 s in. Whatever the lab saw, this wasn't it, and `os list` reads the node's state through the leader, which is a few hops from the moment the node gave up. So the message now carries its own clock: `download stalled for 60 s, after 13107200 bytes in 74 s`, counted from the request. The next lab can read the timing off the reason instead of from the wall clock.

`timeout` wraps any future and hands back a `Result`: `Err(Elapsed)` if time ran out first, otherwise `Ok` of whatever the future returned, here the stream's `Option` of a `Result`. Three layers of wrapping look fussy, but each `match` arm is one distinct outcome, and the compiler won't let us forget one. Commands get the same treatment, with `kill_on_drop(true)` on the child: when the timeout gives up on `output()`, the future is dropped, and dropping it kills `systemd-sysupdate` instead of leaving it to write a slot behind our back. Every one of these ends the update as `Failed` with the reason, which the leader's watch reports straight away, and a `resume` starts a fresh attempt.

A failed update left one more trap, which the 0.3.5 Wyse lab walked into (#2602). Pull a node's network cable during its update, and both tries of the new version fail, as they should: systemd-boot falls back, and the version's entry on the ESP reads `reliaburger-os_2026.49.389+0-2.efi`. Plug the cable back in and retry, and nothing happens. Bun said "staged; rebooting into it" a second after it started sysupdate, the node rebooted straight back into the old version, and the rollout reported that 2026.49.389 had failed its boot checks, though it had never booted at all. systemd-sysupdate counts a version as installed when every one of its transfers has an instance on the target, and the spent entry matches `10-uki.transfer`'s `reliaburger-os_@v+@l-@d.efi` as well as a fresh one does. So it said "already installed, skipping", wrote nothing, and systemd-boot skipped the spent entry, as it always does.

There were two ways to give the version its tries back: rename the entry `+2-0`, or delete it. Reading sysupdate's source settled it. A version with some transfers installed and others missing is *incomplete*, and sysupdate repairs it: each transfer whose instance is already there is skipped ("No need to acquire, already installed"), and the rest are written. So staging now deletes the target's spent entries before it runs sysupdate, and sysupdate writes a fresh `+2-0` UKI from the files bun has just checked, while the `/usr` partitions it wrote last time stay as they are. Renaming would have skipped sysupdate's copy and trusted a file on the ESP that nobody had checked since. The partitions need no re-check, since the UKI pins them by their dm-verity root hash, and a corrupted one fails to mount. Then, before it reboots, bun lists the ESP once more and refuses to reboot unless the target has an entry that's blessed or has tries left. If not, the update fails with "2026.49.389's entry on the ESP, …, has no tries left, so systemd-boot wouldn't boot it", which is what happened, rather than the fallback story the old message told. `os-stage`, the hand-run version in the lab, does the same in shell. `hung-check.sh --restage` runs it against the real sysupdate: it boots 2026.49.0, stages a newer build, renames its entry `+0-2`, stages it again and reboots. With the image's old `os-stage` the second stage printed "already installed" and the node came back on 2026.49.0; with this checkout's, sysupdate repaired the version in 0.2 s and the node came up on it.

Before it reboots, the node writes what it's doing to `/var/lib/reliaburger/os-update.json`: `{"schema": 1, "state": "rebooting", "target": "2026.42.0"}` (the `schema` came later, with #3492, below). That one file answers the hard question after the reboot. If the node comes up on 2026.42.0 and the boot gets blessed, the update worked. If it comes up on anything else, it was a fallback, and bun says so in `/v1/version`:

```rust
pub fn after_boot(saved: OsUpdateState, running: Option<&str>, counted: bool) -> OsUpdateState {
    match saved {
        OsUpdateState::Rebooting { target } if running == Some(target.as_str()) => {
            if counted {
                OsUpdateState::Rebooting { target }
            } else {
                OsUpdateState::Idle
            }
        }
        OsUpdateState::Rebooting { target } => OsUpdateState::Failed {
            reason: format!(
                "booted {} instead: {target} failed its boot checks, so systemd-boot fell back",
                running.unwrap_or("an unknown version")
            ),
            target,
        },
        // ...
    }
}
```

The match guard (`if running == Some(target.as_str())`) is a condition on an arm: the first arm matches a `Rebooting` state only when the running version is its target, and every other `Rebooting` falls through to the second arm. `Option<&str>` compares with `Some(...)` directly, so there's no unwrapping to get wrong.

What's `counted` for? The first version didn't have it, and turned `Rebooting` into `Idle` the moment bun started on the target. But bun starts *before* the boot check passes: that's the whole point of the check, which waits for bun to answer. So on a boot where bun started and then never got healthy, the node had already written `Idle`. Three tries later systemd-boot fell back, bun started on the old version, found `Idle` and had nothing to report. The leader only learnt anything when its 45-minute timeout ran out. Now bun asks whether this boot started counted: systemd-boot sets the `LoaderBootCountPath` EFI variable only when it boots an entry with tries left, the same test the boot-check script makes. On a counted boot of the target, `os-update.json` keeps saying `Rebooting`, so a fallback still reads as one. The node reports `Idle` meanwhile, since the reboot it was waiting for has happened.

The variable doesn't go away when the boot is blessed, though. It's set once, at boot, and stays until the next one, so it says "this boot started on trial", not "this boot is still on trial". For that bun asks systemd whether `boot-complete.target` has been reached (`systemctl is-active -q boot-complete.target`), and says `os_trial: true` in `/v1/version` until it has. That matters to the leader as much as to the node. A first fix kept the marker but still let the leader mark the node Done the moment it answered healthy on the target; if the boot check then failed and the node fell back, the leader had already moved on and never polled it again. Now `watch` waits for `os_trial` to clear before it counts the node done. The node refuses another update while it's on trial, since staging one would overwrite the marker, and once the boot is blessed it writes `Idle` itself.

#### A state file nobody can read

All of that rests on bun being able to read `os-update.json` after the reboot. Here's how `OsSlot::new` read it for a long time:

```rust
let saved = std::fs::read(&paths.state_file)
    .ok()
    .and_then(|bytes| serde_json::from_slice(&bytes).ok())
    .unwrap_or_default();
// ...
let _ = save(&paths.state_file, &saved);
```

It reads nicely, and it's a trap. `.ok()` turns a `Result` into an `Option` and throws the error away. `.and_then` does the same for the decode. `.unwrap_or_default()` then fills in the type's default, and `OsUpdateState`'s default is `Idle`. So "there's no file", "the read failed" and "the file doesn't decode" all became "nothing in progress, nothing failed", and the next line saved that `idle` over whatever was on disk. No log line (#3492).

When does a node get a state file it can't decode? Exactly when the file matters. An OS update to the next release is the new image's bun reading what the old one saved, and a fallback is the old bun reading what the new one saved. If either release adds a state, the other can't decode it: the type is a closed enum. Picture the fallback. The new image saved a `rebooting` the old bun can't read, it failed its boot checks, and systemd-boot fell back. The old bun starts, reads nothing it understands, reports `idle` and erases the evidence. The leader sees a node on the old version with no failure, and waits out its timeout to learn what the node could have told it.

The fix follows the rule from Chapter 14's upgrade marker, because it's the same kind of file: written by one release, read by the next, as the mechanism of the update. Three things changed.

*The file has a number, read as a floor.* It's now `{"schema":1,"state":"rebooting","target":"2026.42.0"}`. The state keeps its shape, and the number sits beside its fields:

```rust
#[derive(Serialize, Deserialize)]
struct SavedState {
    schema: u32,
    #[serde(flatten)]
    state: OsUpdateState,
}
```

`#[serde(flatten)]` tells serde to write the inner value's fields into the outer object instead of nesting them under a `state` key of their own. The same `SchemaFloor::decode` as the marker reads it (Chapter 14, "Floors, not equality"): a number below the floor is refused, a higher one is read if the fields we know still decode, and a file with no number at all is refused too.

*"Can't read" is a state, and it isn't idle.* `load` returns `Result<Option<OsUpdateState>, String>`, three outcomes where there used to be one: `Ok(None)` for no file (that one really is idle), `Ok(Some(state))`, and `Err(reason)`. On `Err` the slot never writes. It reports a new state, `OsUpdateState::Unreadable { file, reason }`, so `/v1/version` says `{"state":"unreadable","file":"/var/lib/reliaburger/os-update.json","reason":"schema 2 (this Bun reads schema 1): unknown state \"verifying\""}`. And it refuses `begin`, because staging would save over the file. How does it end? Our first answer was "someone looks at the file, removes it and restarts bun". Read that again with this chapter in mind: on a published appliance there is no login, so nobody *can*. The node would take no OS update until it was reinstalled. So the way out goes through bun itself. `relish os set-aside --node home-2` asks the node (`POST /v1/os/state/set-aside`, unscoped admin, audited as `os.state_set_aside`) to move the file to `os-update.json.set-aside-<UTC time>` beside it, using the same `set_aside` function as the upgrade marker (Chapter 14, "The way out"). No file is idle, so the slot says so at once:

```rust
pub async fn set_unreadable_state_aside(&self) -> Result<SetAside, SetAsideError> {
    let mut state = self.state.lock().await;
    let OsUpdateState::Unreadable { file, .. } = &*state else {
        return Err(SetAsideError::Readable { state: state_name(&state) });
    };
    // ... re-read the file, then rename it, on the blocking pool ...
    *state = OsUpdateState::Idle;
```

`let ... else` again: the one state this applies to is bound, and every other state leaves with a refusal that names it. A state bun can read is never set aside, whatever it says, because it's the record of the last update. The lock is the slot's own `tokio::sync::Mutex`, held across the rename, so `begin` can't start an update between the check and the move. Before it renames, it reads the file once more. What if the read now works, because the failure at start-up was a passing I/O error? Then the file is sound, and it's the record of the last update: moving it would throw away exactly what we fought to keep. Our first version refused and told the operator to wait for bun's next start, which on an appliance means a reboot. A review asked for better, and better was cheap, because `OsSlot::new` already knows how to judge a saved state. That logic moved into one function, `judge_saved`, which both callers use: it reads how systemd-boot counted this boot, runs `after_boot`, saves the verdict and says whether this is a trial boot. The slot swaps its `Unreadable` for the verdict and answers that nothing was moved, and the handler records `os.state_reread` in the audit log.

Is that a refusal or a success? We first sent a 409, because nothing was moved. But the operator didn't want a file moved. They wanted a node that takes updates again, and they got one. So it's a 200, and `relish os set-aside` exits 0. That makes the answer's shape matter: `{"file", "moved_to", "reason"}` said "moved" just by existing. Now every answer carries an `outcome`, `"moved"` or `"reread"`, and a re-read has `"moved_to": null`. Two rules from the format work shaped that. A field never changes its meaning, so `moved_to` is still "where the file is now", and `null` is the honest value. And a reader must never take an outcome it doesn't know for a success: `SetAsideReport::from_answer` matches on the string, and its last arm turns anything unfamiliar into an error that says relish can't tell whether anything was moved. In Rust terms, the wire has a string and the program has an `enum Outcome`; the `match` between them is where "unknown" gets decided, so we decide it on purpose.

One wrinkle was the audit layer. It records a route's action whenever the handler succeeds, and this route's action is `os.state_set_aside`. A re-read that succeeded would have been logged as a move that never happened. The handler now tags its response with a marker type, `AuditedByHandler`, put into the response's extensions (axum's per-response type map), and the layer skips its own record when it finds one.

Could that judge a boot twice? It's a fair worry: `after_boot` turns a saved `rebooting` into `failed` after a fallback, and a `failed` judged *again* on a later boot of its target would be read as a fresh attempt. Two things prevent it. `judge_saved` counts nothing itself; systemd-boot did the counting, and its variable says the same thing for the whole boot, so the verdict is what start-up would have reached. And the `let ... else` at the top is the guard: once the slot holds a verdict it isn't `Unreadable` any more, so a second request leaves with `Readable` before any file is opened. `a_state_that_reads_now_is_never_judged_a_second_time` asks three times, on a trial boot and on a fallback, and checks that the trial, the state and the bytes on disk stay put.

Bun never does this on its own. That would be the old bug under another name. The move only ever follows an admin's request, and the audit record keeps both paths and the reason.

*The leader stops making the same mistake.* It decoded a node's `os_update` with `serde_json::from_value(...).unwrap_or_default()`, the same trap one step on. A new state only helps if the reader doesn't flatten it back to `Idle`. So the enum got one more variant, for readers only:

```rust
    /// A state this binary doesn't know, as a later release's node might
    /// report. Only a reader holds it; no node saves or reports it.
    #[serde(other)]
    Unknown,
```

`#[serde(other)]` makes a unit variant the catch-all for any tag serde doesn't recognise. `update_from_answer` goes one further and reads *anything* that's there and doesn't decode as `Unknown` (a known name in another shape, a bare string), keeping `Idle` for the one honest case: a node that isn't an appliance leaves the field out. The rule has a name on this project: an unknown value never reads as good.

In the rollout, `needs_attention(node)` is what tells the two new states from the ones `step` knows how to read. A pending node is now asked before it's drained, and either state pauses the rollout there: why move a node's work away for an update it would refuse? An updating node that reports `Unreadable` fails at once, even on the target version and healthy, since nobody has looked yet and nothing will change until they do. `Unknown` on an updating node is treated more gently. It may be a later release's step on the way, so it isn't a failure until the update's 45 minutes run out. It's never `Done`. Why pause at once for one and wait for the other? A pending node hasn't been touched, so pausing costs a `relish os resume`. An updating node has been drained and told to stage, most likely by a leader older than the bun it's talking to, and failing it on sight would pause every rollout an older leader runs at its first node, for a step that's going fine. One gap is left on purpose: a node already on the target is marked `Skipped` when the rollout is planned and never probed, so an unreadable state there doesn't pause anything. It needs no update, and `relish os list` and `relish wtf` still show it. `relish os list` and `relish wtf` (two new findings, `os-update-state-unreadable` and `os-update-state-unknown`) say it too.

The tests: in `src/os/slot.rs`, `a_saved_state_that_does_not_decode_is_not_overwritten`, `a_saved_state_that_does_not_decode_is_not_reported_as_idle` and `a_saved_state_whose_read_fails_is_not_overwritten` were written first and failed against the old code; `an_unreadable_saved_state_is_reported_with_its_file_and_reason` walks each kind of bad file, and `a_slot_that_cannot_read_its_state_refuses_an_update_and_keeps_the_file` ends with the file removed and the slot idle again. For the set-aside, `an_unreadable_state_set_aside_keeps_its_bytes_and_the_slot_takes_updates` moves the file and then stages an update with no restart, `a_readable_state_is_not_set_aside` and `a_state_that_has_gone_is_idle` cover the refusals, `a_state_that_reads_now_is_judged_as_at_start_up_and_nothing_is_moved` compares the verdict with a slot started on the same file, and `setting_an_unreadable_os_update_state_aside_is_audited_with_what_moved` in `src/bun/api/audit_tests.rs` drives it through the router. In `src/os/rollout.rs`, `a_state_the_reader_cannot_decode_is_unknown_and_never_idle` covers the leader's read, and three tests cover the rollout: paused before the drain, not done on the target, and waiting out an unknown state.

What we decided not to do: keep the old bytes aside and carry on as idle (the verdict is still lost to the rollout); guess a fallback from the running version alone (without the file bun doesn't know an update was under way); and fail an unknown state at once on an updating node (a later release's new step would pause every rollout an older leader runs).

The leader reads that failure, marks the node failed and pauses the rollout, rather than waiting for a timeout to guess. A paused rollout keeps its record, and `relish os resume` starts the failed node again under a new run id. That's the same trick Chapter 14's resume uses so the state machine can tell a resume from a second, concurrent start.

Two rollouts that restart nodes must never overlap, and neither must a rollout and a bun upgrade. Checking in the handler and then writing is a race, which Chapter 14 learned the hard way (M13), so the rule lives where writes are serialised, in the Raft state machine. There are two writes, not one. `OsRolloutStart` lands only in an empty slot (or over a paused rollout, which is how a resume replaces it), with an id that's never run, and never while a bun upgrade is active; a bun upgrade's start refuses the other way round. `OsRolloutUpdate` lands only on the active rollout with the same id, while it hasn't ended.

That split came from a review. It used to be one write that did both, and it had a hole. The leader's loop reads the rollout, then spends up to 30 s on a node before it writes what it learnt. `relish os abort` in that window writes `Aborted` and clears the slot, and the loop's late write then found the slot empty and started the rollout again, with the operator's abort gone. Now that late write is refused. A refusal isn't an error from `apply`, which can't fail; it's an answer, `CouncilResponse::Refused { reason }`, that comes back to whoever proposed the entry. The start handler turns it into a 409 and the loop logs it and drops its step.

A start that replaces a paused rollout has to say so. `OsRolloutStart` carries `replaces: Option<ReplacesPaused>`, and a resume fills it with `Resume { id }`, the id of the paused run it read. The state machine lets a start into an occupied slot only when the slot holds a paused run with exactly that id. Before, any start with a fresh id could replace any paused run, so the state machine couldn't tell a resume from an unrelated start that happened to arrive while the rollout was paused. The bun upgrade's start and rollback handlers check for an OS rollout up front too, and turn a refused `UpgradeStart` into a 409, instead of answering 202 for a run the state machine had quietly dropped. Before any of that, the start handler runs the same council check a bun upgrade does: on a council of two voters, taking either down leaves the other without a majority, so the rollout would sit pending for ever, and `relish os upgrade` refuses it up front.

CI runs the whole thing. A lab build makes the image twice, one version apart, and signs both with the lab key. It also writes a lab `os-channel.json` naming the second version, with the same `os_release.py` code and the same canonical bytes as the published channel, signed with the lab key instead of the release key. One node boots the first version and forms a cluster from its seed, the runner serves the second laid out like a GitHub release beside that channel, and `relish os upgrade` has to end with the node healthy on the new version. The run uploads exactly that tree as `appliance-x86_64-next`, so the Wyse lab updates from what CI tested. The workflow runs for any pull request that touches `image/`, `src/os/`, `src/appliance/` or `src/relish/netboot/`. The node's half of an update (the slot, the channel, the rollout), seed preparation and the claim server, and netboot all live in Rust, and these QEMU runs are the only tests that boot them.

Published updates come from the same workflow on `main`. A dispatch with `publish` builds the production image, signs it with the release key and publishes it; so does a scheduled run every Monday at 04:00 UTC, so an appliance cluster picks up Ubuntu's security fixes without waiting for a Reliaburger release. The schedule was paused from October until 0.3.0 had shipped, so the train landing on `main` couldn't publish an OS nobody had tested on hardware yet, and came back in 0.3.5. A week in which no package changed publishes nothing: the `sign` job compares the build's package manifest with the last release's and stops there.

The lab channel is a stand-in, not a back door. relish checks a channel against the release keys compiled into it and nothing else, so it refuses a lab channel. At first that meant the lab had to name the version, `relish os upgrade <version>`, which never reads the channel, while `relish os list` called the newest release unknown. That's a different path from the one a user takes, in the one test that's meant to look like a user. So `relish image download`, `relish os list` and `relish os upgrade` grew a `--key <PEM>` option: check the channel against this public key instead of the release keys. The run already puts the key's public half beside the channel, so the lab passes `--key next/lab-signing-key.pub.pem` and then runs exactly what a user runs.

How do you add a "trust this other key" switch without building a back door? We settled on four rules. The default doesn't move: no `--key`, release keys. `--key` replaces the release keys rather than adding to them, so a lab command reads only its own build's channel and can't quietly accept something else. relish says so out loud: a warning on stderr every time, and the line that reports the check names the key file instead of saying "the release key". And it stays on the operator's laptop. It changes what one relish command believes, for one run, and nothing else: no config file, no API, no Raft entry.

That last rule matters because of the nodes. They never read the channel. The leader passes the version and the channel's URL, and each node fetches that version's `SHA256SUMS` from beside the channel and checks it against the release keys plus the key its own image carries (`os::slot`). A lab image carries the lab key in `/usr`, under dm-verity like the rest of `/usr`, so the trust root for a lab fleet is fixed when the image is built. We could have let `relish os upgrade --key` send the key to the nodes too. That's a remote way to swap a running cluster's trust root, which is the one thing an attacker with an operator's credentials would most like to have. So it doesn't.

### One key for every lab run

Fixing the trust root at build time had a cost we didn't see until the Wyse lab hit it. At first each lab run made a throwaway Ed25519 key on the spot, signed everything with it and threw the private half away. Inside one run that's fine: the image, its next version and the lab channel all share the key. Across runs it isn't. In December the lab's Wyses ran one nightly's build, and the next nightly's `next/` was refused on every node with "SHA256SUMS's signature doesn't match a trusted key" ([#2967](https://github.com/reliaburger/reliaburger/issues/2967)). The node was right. Its image trusted one run's key, and that key no longer existed anywhere. The only way between nightlies was a netboot reinstall, so the lab never ran the update that matters most, from one build to a later one, which is what every release-to-release update does.

So the lab has a key of its own now, kept like the [nightly key](https://github.com/reliaburger/reliaburger/blob/main/docs/releasing.md#nightly-signing-key): the private half is a repository secret, `RELIABURGER_LAB_OS_KEY`, and every lab run signs with it. A unit installed from Monday's run trusts Tuesday's. Three rules keep it from becoming a way into anything else:

- **Only lab images carry it.** The workflow's lab-key step runs only when the build doesn't publish, and a published image keeps the committed release public key, which a test (`ShippedKey`) checks against `src/upgrade/keys.rs`. bun's compiled lists never include the lab key, so a published image, or any released bun, refuses a lab build.
- **It's never a key anything else trusts.** `os_release.py lab-key` reads the secret, derives the public key and refuses it if `src/upgrade/keys.rs` lists it as a release or nightly key. A lab secret set to the release key by mistake would hand the release key to every pull request's run; this way that run fails instead. It also refuses to run at all where the release or nightly key's secret is in its environment.
- **One place makes lab keys.** The workflow used to run `openssl genpkey` inline. Now the step calls `os_release.py lab-key`, and a test reads `appliance.yml` and fails if `genpkey` appears in it, if the lab secret is read anywhere but that one step, or if the release key's secret is read anywhere but the `sign` job.

Where the secret doesn't reach, a pull request from a fork, say, `lab-key` falls back to the old throwaway key and the job summary says "Signed with the throwaway key". That run's CI still tests its own update end to end; only the lab's cross-run update needs the stable key.

Anyone who can push a branch can read a repository secret through the workflow, so the lab key is worth exactly as much as a lab image: machines with an SSH server, on a bench, that we reinstall whenever we like. That's why nothing outside the lab trusts it. Losing it costs a new key pair and one netboot reinstall of the lab.

All three commands share one small type in `src/relish/image.rs`:

```rust
#[derive(Debug, Clone)]
pub struct ChannelTrust {
    keys: Vec<PublicKey>,
    /// The `--key` file, when there is one.
    operator_key: Option<PathBuf>,
}
```

`ChannelTrust::from_key_file(None)` gives the release keys, and `from_key_file(Some(path))` reads and parses one Ed25519 PEM key. The fields are private, so nothing outside the module can push a key in some other way. `verify` wraps `OsChannel::verified` and makes its errors say which key failed. Without `--key`, a failed check adds a pointer to `--key`, since a lab channel is by far the likeliest reason. With it, the error names the file. Rust's `match` on a tuple, `(&error, &self.operator_key)`, picks the message for each pair of cases, and the compiler makes sure no pair is left out.

At first `relish os upgrade` took `--key` only when it read the channel, which is when you don't name a version. clap's `conflicts_with = "version"` turned the other case into an argument error, so a key that would silently do nothing was refused instead. Since the format check below, relish reads a named version's signed `SHA256SUMS` too, so the key does something either way, and the conflict is gone. The tests in `src/relish/image.rs` check the lab channel from `os_release.py` against each kind of trust: refused by the release keys with a pointer to `--key`, accepted with its run's key, refused with any other key, and the release keys gone once `--key` is given. CI's OS update test now runs `relish os list --key` and expects the next version to be the newest, then `relish os upgrade --key` without naming it. A test in `src/os/channel.rs` still pins down the channel itself: it passes every rule a published channel does with its run's key, and fails the signature check against the release keys.

### An image is a bun upgrade too

Every OS image carries a bun. So rolling an image across a cluster is also a bun upgrade, and Chapter 14's rule applies to it: before 1.0, a release that changes the cluster formats (the protocol and state generations in `src/compatibility.rs`) needs a fresh cluster. A node refuses peers and state of another generation, so the first node to come back on the new image would refuse its own data directory and its neighbours, and the rollout could never finish. `relish upgrade` has refused such a jump since 0.2, through `format_change`. Nothing on the OS path looked (#2566). A 0.3.3 cluster (protocol 61, state 76) told to take an image built with 0.3.4's bun (62, 77) would have bricked its first node.

The fix is a refusal, and the hard part is knowing what to compare. The cluster's pair is easy: `/v1/version` reports it. The image's pair is inside a compressed, verity-protected `/usr` partition, and we don't want relish downloading 500 MB to find two numbers. So the build writes them down. Right after it fetches bun, `appliance.yml` runs `bun --compatibility` on the runner (the image job runs on the image's own architecture, so the binary runs), and `os_release.py compatibility` writes the answer beside the image as `reliaburger-os_<version>.compatibility.json` and adds a line for it to the release's `SHA256SUMS`, before the sums are signed:

```json
{"protocol":62,"state":77,"version":"0.3.5"}
```

Why a file in `SHA256SUMS` rather than a field in the signed `os-channel.json`? Three reasons. The nodes never read the channel; they read `SHA256SUMS`, so that's the one place both sides look. A named version, such as a downgrade or the lab's broken build, isn't in the channel at all. And `OsChannel` denies unknown fields, so a new field would make every 0.3.4 relish refuse the new channel. An extra line in `SHA256SUMS` costs nothing: a node takes only the three files it needs (`slot::wanted`) and ignores the rest. The signature over `SHA256SUMS` vouches for the new file like any other, so it needs no signature of its own.

Both sides then make the same decision, in `crate::os::format_refusal`:

```rust
pub fn format_refusal(
    version: &str,
    running: Option<Compatibility>,
    image: Option<Compatibility>,
) -> Option<String> {
    // ... `None` for either side is refused, saying which ...
    crate::upgrade::compatibility::format_jump(running, image).map(|jump| {
        format!(
            "OS {version}'s bun changes the cluster formats ({jump}), so it needs a fresh \
             cluster, not `relish os upgrade`; {FRESH} (see {policy})"
        )
    })
}
```

`format_jump` is the comparison `relish upgrade`'s `format_change` used to make inline, moved into `crate::upgrade` so both paths share it. It returns `Some("protocol 61 -> 62, state 76 -> 77")` or `None`, which is why the message can name both pairs without any more code. `Option::map` turns a `Some(jump)` into `Some(message)` and leaves a `None` alone: "if there's a jump, describe it". Python would write `message if jump else None`; Rust does it without the `if`, and the type says the answer may be missing.

What about a release that doesn't say, which is every OS release built before this change? We had three choices: let it through, refuse it, or refuse it unless the operator passes `--force`. Letting it through is what bricked the node in the first place. `--force` sounds kind, but it can't work. The nodes run the same check, and the only way to tell them to skip it would be a new field in the stage directive or in `DesiredState::os_rollout`, which is a wire and state change in a release we promised wouldn't make one. A flag that relish honours and every node ignores is worse than no flag. So unknown is refused, with no override, and the message says why and what to do: install the new image on a fresh cluster with `relish netboot` and `relish machines claim`.

relish checks every architecture the cluster runs. It asks each node its platform with `node_platforms`, the same function `relish upgrade` uses to pick an artefact per node, then fetches each architecture's `SHA256SUMS` and signature, checks them against the release keys (or `--key`), fetches the formats file and checks its hash against the sums. Only then does it ask the leader to start. The node does the same in `OsSlot::stage`, against its own `CURRENT`, right after it verifies the sums and before it downloads a single image. So a rollout started some other way, by an older relish or a hand-written `curl`, still stops at its first node: the node reports `Failed` with the reason, the leader pauses the rollout on it, and no slot has been written.

The tests follow the two paths. In `src/relish/os.rs`, a fake bun API (an axum router answering `/v1/version`, `/v1/upgrade/cluster` and `/v1/os/rollout/start`) and a fake GitHub release count how many rollouts relish starts: none for a jump, none for a release that doesn't say, none for sums another key signed, one when the pairs match. In `src/os/slot.rs`, the existing staging tests serve a formats file with `CURRENT` in it and still end in a reboot, while one with `CURRENT` plus one ends `Failed` naming both pairs, with nothing staged and neither sysupdate nor the reboot run. A rollout test feeds that refusal back through `step` and checks the node is marked failed and nobody else is told to update. `scripts/release/test_os_release.py` covers the writer: it refuses an answer without two non-negative integers (Python's `True` is an `int`, so it checks `type(value) is int`), refuses to touch sums that are already signed, and lists the file once.

A cold review of the check found three ways it could hurt the command it guards. Each download had a connect timeout and an idle timeout, but nothing bounded the whole thing, so a release host that sent a byte every few seconds could hold `relish os upgrade` for good. The files it reads are a few hundred bytes, yet it would read whatever arrived into memory. And a 503 from `/v1/upgrade/cluster` for any reason but "no council", such as a leader election, now failed `os upgrade` outright where before it hadn't asked at all. So the check now runs inside one `tokio::time::timeout` of two minutes, reads each file through `fetch_capped`, which stops at 1 MiB, and asks the cluster up to three times a second apart before a 503 counts. `tokio::time::timeout` wraps a future and answers `Err(Elapsed)` if it isn't done in time; dropping the inner future cancels the downloads in flight, which is how Rust's async cancellation works, with no flag to check. The cap reads the body as a stream of chunks, so it refuses at the first chunk past the limit instead of after buffering it, and refuses at once when `Content-Length` already says too much.

The deadline's test fell into the trap from the download section above. Its stand-in release host sent headers and one byte the moment it accepted a connection, without reading the request. On a fast machine the request went out first and the test passed. Under `make coverage` on CI the client was slower, hyper got the answer before it had asked, dropped the connection, and the check failed at once with "error sending request" instead of running into its deadline. The stand-in now reads the request first, as the download tests' server does. The same failure showed a second, smaller bug: the message began "cluster initialisation failed", because the image and OS commands built their errors from `RelishError::InitFailed`, the variant meant for `relish init`. They have their own variants now, `Image` and `Os`, which print the message with no prefix. The bare-metal side had the same habit: `relish machines`, `relish cluster create --bare-metal` and `relish image seed` each funnel their refusals through a small `failed()` helper, and both helpers built an `InitFailed` too, so a machine named twice on the claim's command line read "cluster initialisation failed: home-1 is named twice". Those helpers now build `Machines` and `BareMetal`. The variant is the whole fix: `#[error("{0}")]` is `thiserror`'s way of saying the message is the string the variant carries and nothing more.

The helper that fetches each file is a closure: `let fetch = async |http: &reqwest::Client, url: &str| { … };`. An *async closure* (stable since Rust 1.85) returns a future that may borrow its arguments, which a plain closure returning `async move { … }` can't express without naming lifetimes. The review also noticed that the tests only covered a single node, because the fake answered "no council". A second fake now plays a two-node cluster, `n1` on x86_64 and `n2` on aarch64, answering through the relay, and a release whose aarch64 build changes the formats is refused while its x86_64 build matches.

The lab had to change in one place. The fallback test names the broken version, so relish used to read no channel and needed no key. Now it reads that version's signed `SHA256SUMS`, which the lab signs with its run's key, so the test passes `--key` there too.

### Keeping /etc in step

Remember the cost we put off at the start, when `/etc` went onto the data partition? An OS update writes a new `/usr` and a new UKI, and that's all it writes. So a node installed from one image keeps that image's `/etc` forever: new CA certificates, a changed linker path or a unit some later image enables never arrive. That's fine for a spike and wrong for a product.

Debian solved this decades ago for packages, and its rule is worth stealing. dpkg calls the files in `/etc` *conffiles*, and on an upgrade it asks one question per file: did the administrator change it? If not, the new version replaces it. If so, the administrator's version stays. To answer that question you need a record of what you shipped last time, so dpkg keeps a hash of every conffile it installed.

We do the same, with two pieces. The build copies the finished `/etc` into `/usr/share/factory/etc`, so every image carries a pristine copy of its own `/etc` inside the read-only, verity-checked `/usr`. That's a four-line `mkosi.finalize` script: finalize scripts run after every other step has written to `/etc`, presets included, so the copy is the real thing. Then, on the first boot of each new version, `reliaburger-etc-sync.service` compares three things for every path: what the new image ships, what's on the node now, and what the last sync installed (kept in `/var/lib/reliaburger/etc-factory`). A file that still matches what we installed follows the new image. A file the node changed stays, and the boot log names it. A file the new image dropped goes, unless the node changed it. And the node's own files (its identity under `/etc/reliaburger`, `passwd` and `shadow`, SSH host keys, `machine-id`) are never compared at all.

There's a small trap in enabling the service. A preset would put its `WantedBy=` symlink in `/etc`, and `/etc` is exactly the thing an old node never gets from a new image. So the symlink ships in `/usr/lib/systemd/system/sysinit.target.wants/` instead, where systemd looks too, and where an OS update does write.

The first version hashed each file with its own `sha256sum` and read its mode with its own `stat`: two processes per file, for about 480 files. On the aarch64 boot test, which runs under emulation in CI, that held up boot by 90 seconds. The fix hashes the whole tree in one go:

```bash
scan() {
    local -n into=$2
    local -A hash=()
    local line type mode target rel
    while IFS= read -r -d '' line; do
        hash[${line#*  }]=${line%% *}
    done < <(cd "$1" && find . -type f -printf '%P\0' | xargs -0 -r sha256sum -z --)
    while IFS=$'\037' read -r -d '' type mode rel target; do
        case $type in
            l) into[$rel]="l $target" ;;
            f) into[$rel]="f ${hash[$rel]} $mode" ;;
        esac
    done < <(cd "$1" && find . ! -type d -printf '%y\037%m\037%P\037%l\0')
}
```

If you mostly write Python, read `local -A hash` as `hash = {}` (a bash associative array), and `local -n into=$2` as "`into` is another name for the caller's variable whose name is in `$2`", which is how bash passes a dictionary by reference. `< <(...)` feeds the loop from a command, and every name travels between NUL bytes (`-print0`, `-z`, `read -d ''`), the only byte a path can't contain. That's the same reason Rust's `std::ffi::OsStr` exists: a file name isn't text until you check. The `\037` is the old ASCII unit separator, and it isn't decoration. Our first try split fields on tabs, and `read` treats a tab as whitespace, collapsing the empty link target of every regular file and shifting the name into the wrong field. Nine tests in `image/tests/test_etc_sync.py` run the real script against temporary directories, and they caught it before any machine did. A full `/etc` of 1,439 files now syncs in 0.2 s, and the emulated boot reaches it at 10 s.

### Answers a script can read

The appliance commands were written before 0.2.7 made every `relish` command print JSON ([Chapter 19](19-built-for-agents.md)), so for a while they refused `-o json` (#1709). Each one printed its result as it went, with `println!` calls scattered through the work. Giving them JSON meant pulling the result apart from the printing.

So each command now builds one value and prints it once. `relish os status` builds an `OsStatus`, `relish image download` a `Downloaded`, `relish cluster create` a `ClusterCreated`, and so on. Each derives `Serialize` for scripts and implements `Display` for people, and `print_output` picks one by the `-o` flag:

```rust
#[derive(Debug, Clone, Serialize)]
pub struct OsStatus {
    pub active: Option<OsRollout>,
    pub last: Option<OsRollout>,
}

impl fmt::Display for OsStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match (&self.active, &self.last) {
            (Some(rollout), _) => f.write_str(&render_rollout(rollout)),
            (None, Some(last)) => { /* "No OS rollout in progress. The last one:" */ }
            (None, None) => writeln!(f, "No OS rollout in progress, and none has run."),
        }
    }
}
```

`Display` is Rust's trait for "how this looks as text", the one `format!("{}")` calls, much as `__str__` is in Python or `String()` in Go. The table code didn't change. It just moved from the command into `fmt`, so the people's view and the scripts' view are made from the same value and can't drift apart. A script asking `relish -o json os status` with no rollout gets `{"active": null, "last": null}` rather than a sentence it would have to parse.

Lines that report work in progress, such as each file `image download` checks, go through `progress`. That prints to stdout for people and to stderr under `-o json`, so stdout holds exactly one JSON document. `cluster create` has a question too: without `--yes` it waits for the operator to say the master key is backed up. Under `-o json`, that question goes to stderr as well.

Two commands stay interactive and refuse `-o json`. `relish machines claim` asks the operator to compare each machine's claim key with its console, one at a time, and that question is the point of the command. `relish netboot` serves installs until it's stopped, so it never has a result to print.

## Becoming a node

A freshly installed appliance knows nothing. It has bun, an empty data partition and a network card. Before bun can start, the machine needs a `node.toml`, a certificate signed by the cluster's CA and the cluster's master key. Where do they come from on a box with no login?

From a *seed*: a small tarball with a `seed.toml` in it. Node 1's seed is a *create* seed, and carries the cluster's freshly made keys. Every other machine's is a *join* seed, and carries only a join token: single-use, bound to that machine's node name, and good for a week at most. `relish cluster create --bare-metal` makes all of them on the operator's laptop, so the cluster's keys are born there and nowhere else.

The create seed carries one more thing: the council size. An appliance cluster grows its council to five voters rather than the usual seven (`--council-size` changes it), because the lab it was built for is ten 2 GB Wyses, and two more voters would buy one more tolerated failure at the price of two more machines doing council work. Node 1 commits the size to the council when it bootstraps, so every later leader reads the same number. Chapter 2's "Five voters, not seven" has the reconciler's side.

### Waiting for the backup

Born on the laptop also means the laptop holds the only copy. Lose it before node 1 boots and the cluster never existed; lose it later and `relish council recover`, which needs the master key, has nothing to work with. The first version of `relish cluster create --bare-metal` printed `Back up ~/home-cluster/secrets` between a list of seeds and the relish context, where nobody reads anything. So now it stops and waits. Both commands that make a cluster's keys, `cluster create --bare-metal` and `machines claim --create`, print what to back up and why, then ask `Type yes once it's backed up:` until the answer is yes. Nothing goes out (no stick instructions, no seed over the network) before that.

A prompt that waits has an obvious failure mode: a script, or CI, with no one at the keyboard. Reading stdin there either hangs or reads end-of-file straight away, depending on what's attached. Neither is a good answer, and the first is worse. So the decision is made before anything is created, from two facts:

```rust
pub fn backup_check(yes: bool, terminal: bool, secrets: &Path) -> Result<BackupCheck, RelishError> {
    match (yes, terminal) {
        (true, _) => Ok(BackupCheck::Remind),
        (false, true) => Ok(BackupCheck::Ask),
        (false, false) => Err(RelishError::BackupConfirmationRequired {
            secrets: secrets.to_path_buf(),
        }),
    }
}
```

`--yes` prints the reminder and carries on, and the CI scripts that boot appliance VMs pass it. A terminal without `--yes` gets the question. No terminal and no `--yes` is refused with an error naming `--yes`, before a single key exists, so a script that forgot the flag leaves no half-made cluster behind. `terminal` comes from `std::io::stdin().is_terminal()`, a method of the standard library's `IsTerminal` trait. In Rust a trait's methods are only callable where the trait is in scope, so the caller needs `use std::io::IsTerminal;` first, even though `Stdin` already implements it.

The question itself takes its input and output as parameters rather than reaching for stdin and stdout:

```rust
pub fn confirm_backup(
    input: &mut impl std::io::BufRead,
    output: &mut impl std::io::Write,
    secrets: &Path,
) -> Result<(), RelishError> {
```

`impl BufRead` in argument position means "any type that implements `BufRead`". It's a generic parameter without the angle brackets, and the compiler makes a copy of the function for each type it's called with, much as a C++ template would. The real caller passes `std::io::stdin().lock()`; the tests pass a `std::io::Cursor` over a byte string, so `"\nno\nlater\nyes\n"` checks the loop asks four times, and `""` checks that end-of-file (Ctrl-D, or a pipe that closes) refuses with `BackupNotConfirmed` rather than spinning. `read_line` returns how many bytes it read, and zero is the only way Rust's standard library says end-of-file. Go's `bufio.Reader` returns `io.EOF` as an error instead; Rust treats it as a successful read of nothing.

Refusing wasn't the end of it. The question comes after the keys are written, so the operator can copy them before answering. A Ctrl-D therefore left a whole cluster directory behind, master key included. Running the command again then failed with "already holds a cluster", and the error told the operator to delete the directory by hand. Now `create_confirmed` does both steps: it runs `create`, then asks, and on any refusal it removes what `create` wrote. Nothing has left the laptop at that point, so the cluster never existed.

The first version got "what `create` wrote" subtly wrong, and review caught it. It listed the directory before `create`, then removed every new entry *after* the question. But the question tells the operator to copy the keys somewhere safe, and an operator in a hurry copies them into the cluster directory. A Ctrl-D then deleted the only copy too. So `create_confirmed` now walks the tree twice: before `create`, and again as soon as `create` returns, before asking. It removes exactly the difference between the two, files first, then directories deepest first and only when they're empty. Anything that appears while the question waits survives, and so does anything in a `secrets/` that was already there. The root backup's identity lives outside the directory, under relish's state root, and goes too: it's named after this cluster's root, so it opens nothing else. The walk skips a directory it may not read, or an entry that vanishes while it looks, rather than failing the command. A skip may only ever keep things. So nothing inside a directory either walk skipped counts as written, even if its mode changed in between and its old contents suddenly look new. Then the refusal names every skipped directory. A `secrets/` you can write to but not list really does get the new `master.key`, so relish says it couldn't check there, rather than leaving the key behind in silence. The confirmation arrives as a closure, `impl FnOnce() -> Result<(), RelishError>`: `FnOnce` is the trait for a function value that may be called once. So `cluster create --bare-metal` passes the real prompt, `machines claim --create` passes its own, and the tests pass a Ctrl-D.

Three black-box tests in `tests/suite/bare_metal.rs` run the real binary with stdin from `/dev/null`: `cluster create --bare-metal` without `--yes` exits 1 and leaves no directory, with `--yes` it makes the cluster and prints the reminder, and `machines claim --create` without `--yes` fails before it tries to reach the machine. That last one points at an address in TEST-NET-1, where nothing answers, so a check in the wrong place shows up as a test that fails or hangs, not one that passes.

### A state machine that can lose power

`bun appliance prepare` turns a seed into a node. It runs at every boot until there's a `node.toml`, and a machine can lose power at any point along the way. So rather than a script that does five things in order, it's a function that looks at what's on disk and says what to do next:

```rust
pub fn next_step(seed: Option<&Seed>, disk: Disk) -> Step {
    if disk.node_toml {
        return Step::Done;
    }
    match seed {
        None => Step::NoSeed,
        Some(Seed::Legacy { .. }) => Step::InstallLegacy,
        Some(Seed::V1 { config, .. }) => match (config.role, disk.identity, disk.master_key) {
            (SeedRole::Create, true, true) => Step::WriteConfig,
            (SeedRole::Create, _, _) => Step::InstallBootstrap,
            (SeedRole::Join, false, _) => Step::Enrol,
            (SeedRole::Join, true, false) => Step::FetchMasterKey,
            (SeedRole::Join, true, true) => Step::WriteConfig,
        },
    }
}
```

Matching on a tuple is one of Rust's quiet pleasures. The compiler checks that the arms cover every combination of role and two booleans, so a case nobody thought of is a compile error rather than a machine stuck at boot. `_` matches anything, and `Seed::Legacy { .. }` matches that variant whatever its fields hold. The loop around it does the step, then asks again, until the answer is `Done`. Pull the plug half-way through enrolling and the next boot simply picks up where the disk says it was. And because `next_step` touches nothing, the tests are a table of inputs and the step each should give.

A join seed's token buys a certificate, and the certificate buys the master key: `GET /v1/cluster/master-key` answers only a caller presenting a node certificate the cluster signed and hasn't retired. The token never sees the key. "Hasn't retired" is about the node, not the certificate. Decommissioning a node records its id as retired, and its certificates stay valid until they expire. So the test retires a worker and then asks with two of its certificates, one it had before and one never issued, let alone revoked. Both are refused because the node is retired: the router's retired-peer layer turns them away before the handler's own check runs. That check, `validate_peer` in `sesame::renewal`, gets a unit test of its own, so it would still hold if the layer were ever dropped: the same leaf passes, then fails once the node is retired, while another node's leaf from the same CA still passes. Like certificate renewal, the handout checks the caller against the security state the leader has confirmed with a quorum, so a follower refuses with a 503 and the joiner asks the next member, as it already does when it enrols.

`relish image seed` makes those join seeds for machines added later. It asks the running cluster for each token, so it needs a cluster to test against. `add` builds its client from relish's local context, which a test can't point anywhere, so the work moved into `add_with`, which takes the client as an argument, and `add` just passes the local one. The suite test runs `add_with` against an in-memory council. The seed it writes is a join seed with no master key. Its token is bound to the new node's name, and the council accepts it for that name and refuses it for any other. The fleet lists the new machine, so seeding the same MAC again is refused before a second token is minted.

A create seed is different: it carries the master key itself. Once its files are installed, the copy it came from has to go, and an unlink isn't enough, because it only drops the name and leaves the blocks readable. So `zero_and_remove` writes zeros over the whole file, `sync_all`s them, and only then removes it. That covers the seed file on an RBSEED stick and the seed a claim delivered. The claimed copy is also cleared on the boot that finds `node.toml` already in place, in case the power went between writing one and clearing the other. The tests watch through a hard link. A second name for the same file survives the unlink and still sees the same blocks, so it can check every byte is zero.

Or does it? The claimed seed lands in `/var/lib/reliaburger/claim`, on the data partition, and that's Btrfs. Btrfs is copy-on-write: it never writes over a block in use, it writes the new data somewhere else and moves the file to point at it. So the zeros went into fresh blocks, the file read back as zeros, the hard-link test passed, and the master key sat in the old blocks until Btrfs happened to reuse them. The test was checking the file, and the file was fine. The disk wasn't.

Btrfs has a per-file switch for this, the `NOCOW` attribute (`chattr +C`). A file with it set is written in place, so the zeros land on the seed's own blocks. The catch is that a file can only take the flag while it's empty, but a new file inherits it from its directory. So prepare now makes the claim directory with `make_claim_dir` before the claim server starts, and turns `NOCOW` on for the directory itself. Every file the claim writes into it starts out written in place.

There's no `chattr` crate in our tree, and we don't need one. `chattr` is an `ioctl` on an open file descriptor: `FS_IOC_GETFLAGS` reads the inode's flags into an `int`, and `FS_IOC_SETFLAGS` writes them back. The `libc` crate has both request numbers but not the flag, so `FS_NOCOW_FL` is a constant of ours, `0x00800000` as in `linux/fs.h`. Calling `libc::ioctl` is `unsafe`, because Rust can't check what a C function does with the pointer we give it. The `// SAFETY:` comment carries the argument instead: the `File` keeps the descriptor open for the whole call, and the kernel reads or writes one `int` that outlives it. That's the deal with `unsafe` in Rust: it doesn't switch the checks off, it says "here the human checked", and the comment says what they checked.

Not every filesystem has the flag. tmpfs and ext4 refuse it, with `ENOTTY` or `EOPNOTSUPP` depending on the kernel. Those overwrite in place anyway, so `make_claim_dir` reports `CopyOnWrite::Unsupported` and the claim carries on. An older ext4 may even accept the flag and quietly drop it, so the function reads the flags back and believes only what stuck. On macOS, where relish's tests also run, the function exists but always says `Unsupported`; the `#[cfg(target_os = "linux")]` attribute leaves the `ioctl` out of that build. The unit test checks the honest version of the claim: on Linux, the function says `Off` exactly when the flag reads back as set. On a Btrfs scratch disk in the Lima VM, the directory took the flag and a file made inside it had it too; on tmpfs and ext4 it said `Unsupported` and went on.

That still isn't a promise that the key is gone from the hardware. An SSD or eMMC remaps writes under the filesystem for wear levelling, so even an in-place overwrite may leave the old copy in a flash cell the drive won't show us. Nothing a program does through a filesystem fixes that. The real protection is that the seed lives on the disk for minutes, between the claim and the end of prepare, and nothing on the disk says where it was.

A hard link proves the function, not the stick. A FAT stick has no hard links, and its delete only marks the directory entry and frees the clusters, so an unlinked seed is still sitting in the image. So CI's seeded pair boots node 1 from a real RBSEED stick: `make-seed-stick.sh` builds the FAT image, and QEMU plugs it in as a USB drive. Once the cluster is up, the test reads the raw image on the runner. `seed_wiped.py` looks for every 64-byte run of node 1's seed, and finding even one fails the run. Node 2 still gets its seed as a credential, so one run covers both ways in.

### Claiming over the network

Seeds on a USB stick work, but you have to walk the stick round. So a machine that boots with no seed becomes *unclaimed* instead. It makes a self-signed key, shows a short fingerprint of it on its monitor, announces itself over mDNS as `_rb-unclaimed._tcp`, and serves a tiny API on port 9119: `GET /v1/claim` says what it is, and `POST /v1/claim` with a seed claims it, once. From there it carries on exactly as if the seed had come on a stick.

The interesting part is trust. Anyone on the LAN can answer mDNS, and node 1's seed carries the cluster's keys. A certificate authority can't help, because the machine made its key thirty seconds ago and nobody has signed it. What we can do is what SSH does the first time you connect: show the key's fingerprint and ask a human to compare it with the machine's console. relish fetches the machine's details, prints `claim key 3f9a-12bc-77de-0a41`, and asks whether the monitor shows the same. If it does, relish posts the seed over a connection that accepts that one certificate and nothing else.

Doing that in Rust means writing our own rustls certificate verifier. rustls describes one as a trait, `ServerCertVerifier`, and calls its methods during the handshake:

```rust
impl ServerCertVerifier for ClaimKeyVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        /* ... */
    ) -> Result<ServerCertVerified, rustls::Error> {
        let fingerprint = certificate_fingerprint(end_entity);
        if let Ok(mut seen) = self.seen.lock() {
            *seen = Some(fingerprint.clone());
        }
        match &self.expected {
            Some(expected) if *expected != fingerprint => Err(rustls::Error::General(format!(
                "the machine's claim key is {fingerprint}, not {expected}"
            ))),
            _ => Ok(ServerCertVerified::assertion()),
        }
    }
    // ...the signature checks delegate to rustls's own.
}
```

The `'_` in `CertificateDer<'_>` is an elided lifetime: the certificate borrows bytes from the handshake, and `'_` says "some lifetime the compiler can work out", without our naming it. The verifier ignores the server name and the CA chain completely. The SHA-256 of the certificate is the whole identity. With `expected` unset, on the first look, it accepts anything but records what it saw in `seen`, an `Arc<Mutex<Option<String>>>` that relish reads once the request is done. That's a `std::sync::Mutex`, not tokio's, which [CLAUDE.md](https://github.com/reliaburger/reliaburger/blob/main/CLAUDE.md) normally frowns on. Here it's right: rustls calls the verifier synchronously, and the lock is held only long enough to store one string. Nothing awaits while holding it.

Notice what the verifier doesn't skip. The certificate must still match the key that signed the handshake, so a machine that merely *copies* another's certificate can't finish connecting. The test for all this runs the real claim server on loopback: a post pinned to the wrong fingerprint never connects and the seed never lands, then the right one claims the machine.

The pinning only helps if the human's answer is read properly, and at first nothing tested the question itself, because it read the real stdin. So the question became `confirm_with`, which takes the terminal flag, the input and the output as arguments:

```rust
fn confirm_with(
    machines: &[(String, IpAddr, String)],
    is_terminal: bool,
    mut input: impl std::io::BufRead,
    mut output: impl std::io::Write,
) -> Result<(), RelishError>
```

`impl BufRead` in argument position means "any type that implements this trait", picked at compile time, much like a Go function taking an `io.Reader`, except that Rust builds a separate copy for each concrete type, so there's no interface dispatch at run time. The real command passes `stdin().lock()` and `stdout()`. A test passes a byte slice of typed answers (`&[u8]` implements `BufRead`) and a `Vec<u8>` that collects the prompts. The tests check that each machine is shown with its short key, that a "no" stops at that machine without asking about the next, that only `y`, `Y` and `yes` count (an empty answer or end of input is a no), and that without a terminal it refuses and points at `--trust-lan`.

The other end of the claim needed a limit too. Until it's claimed, the machine accepts a seed from anyone on the LAN (it has to: it doesn't know its owner yet), and the parser capped the gzipped body at 1 MiB and each file at 1 MiB. Neither caps what the body *unpacks* to. Deflate squeezes zeros about a thousand to one, so a 1 MiB body can hold 950 files of 1 MiB of zeros each, and the parser read every one into memory before noticing there was no `seed.toml`: nearly a gigabyte on a 2 GB Wyse, repeatable in parallel. A tar entry's header states its size before its bytes arrive, so `from_tar_gz` now adds the sizes up as it goes and refuses the seed (`SeedError::TooLarge`) as soon as they pass 4 MiB, before it reads the entry that would cross the line, and refuses a 65th entry (`SeedError::TooManyFiles`). A real create seed is under ten files and a few KiB. Belt and braces, the decompressed stream is also wrapped in `Read::take`, which stops a reader after a set number of bytes, so even a stream of nothing but tar headers ends.

### A name for each machine

Every appliance image sets its host name to `reliaburger` (mkosi's `Hostname=`), so in the 0.3.5 lab every Wyse's SSH prompt, journal line and DHCP lease said `reliaburger`, and you told them apart by IP address (#2604). The machine has a better name the moment it's claimed: the node name in its seed, which ends up in `node.toml`. So `name_host` in `prepare.rs` reads `node.toml`, writes the name to `/etc/hostname` for the boots after, and sets it on the running kernel with `nix::unistd::sethostname`. Prepare calls it once `node.toml` is written; bun calls it on every start on an appliance, so the machines claimed before this got their names too. `/etc/hostname` was already one of the files `etc-sync` never compares, since each node's differs. A node name that isn't a valid host name (a DNS label of up to 63 letters, digits and hyphens) leaves the old one in place with a line on the console, and so does any error: a node that can't rename itself still starts. The test writes a `node.toml` naming `wyse-2` and checks the file says so; the kernel half runs only when the paths are the real ones, like the SSH key install next to it, because a test that renamed the machine running it would be a poor neighbour.

### A window in the firewall

One more problem. Each node's perimeter firewall lets cluster ports through only from known nodes, the operator, and the bootstrap peers in `node.toml`. A machine claimed into a running cluster is none of those yet, so its enrolment request is dropped before it can show its token. Editing every node's `node.toml` for each new machine defeats the point of claiming.

So `relish machines claim` first asks each node to open a *join window*: `POST /v1/perimeter/admit` with an address and up to 60 minutes. The agent keeps the windows in a map from address to closing time, and the firewall loop, which already rebuilt the ruleset whenever gossip membership changed, now also rebuilds it when the set of open windows changes, adding them to the bootstrap peers. When the window closes, the next tick drops it again. By then the machine has joined, and gossip lets it in for good. The window only lets packets in: enrolment still needs the token, and the cluster ports still need certificates. A stick seed gets no window, because it can sit in a drawer for a week.

### An address networkd didn't configure

0.4.0's failover address ([chapter 3](03-talking-to-each-other.md#one-address-one-owner)) puts a second address on the node's wired interface, one systemd-networkd never configured. That's a problem in waiting. networkd owns the link through `80-wired.network`, and when it reconfigures a link (a DHCP renewal that changes something, a `networkctl reconfigure`) it may remove addresses it doesn't know, and the holder would lose the cluster's front door behind Bun's back.

Bun doesn't trust the address to stay. While it holds one, it looks at the interface every second, and an address that has gone missing goes straight back on, with what's left of its lease as its lifetime. A removal between two checks still costs up to a second of refused connections. Whether the image should also tell networkd to leave foreign addresses alone, with a `KeepConfiguration=` drop-in ([systemd.network(5)](https://www.freedesktop.org/software/systemd/man/latest/systemd.network.html)), is a question for the spike on real hardware, so `80-wired.network` doesn't change yet.

The image's own test of it is the appliance workflow's failover trio, `image/tests/failover-trio.sh`. Three appliance VMs boot from their seeds on one bridge, a fourth party (the runner) asks the address for an answer five times a second, and the test moves the address by hand, then kills the holder's QEMU outright, which is as close to pulling a power cord as a hypervisor gets, then boots that machine again. Each step has a budget: 10 s for the move, the exit test's 15 s for the power cut, and the address mustn't move back when the machine returns. The in-process cluster test and the bridge test in a Lima VM check the same rules, but only the image has the real networkd, the real capabilities and a kernel removing an expired address on a small, slow machine. The gaps are measured by a short Python script, `failover_gaps.py`, because a shell `while` loop around `curl` can't keep a steady five-a-second pace, and its arithmetic has unit tests of its own in `make test-ci-scripts`.

### When a claim goes half right

Review of the 0.3.0 train found two ways a claim could leave a cluster directory nobody could use.

The first was a typo. Name the same machine twice, `192.168.1.51 192.168.1.52 192.168.1.51`, and `create` made three nodes and wrote three seeds. But a seed's file on the stick is named after its MAC, so the third seed landed on top of the first. Node 1's seed, the one carrying the cluster's keys, became a join seed for `home-3`. The cluster never started. And running the command again, without the typo, failed with "already holds a cluster", because `fleet.json` was already there. Now `create` checks first, before it writes a byte: `refuse_repeats` refuses any machine whose MAC or address appeared earlier in the list, and names both. Putting it in `create` means `cluster create --bare-metal` gets it too, and no caller can forget it. `machines claim` checks twice more, because a target isn't a machine yet. Before it contacts anything, it refuses two targets that resolve to the same address (`192.168.1.51` and the MAC that announced it, say). After it has asked each machine what it is, it refuses two answers with the same MAC: one machine reached at its IPv4 and its IPv6 address. Names can't repeat, because `create` numbers them.

The second was a machine that didn't answer when the seed went out. The loop that posted seeds used `?` on each post, so the first failure returned at once. The machines after it never got their seeds, and `fleet.json` already listed them all, so again the command couldn't simply be run again. Now `deliver_seeds` posts to every machine whatever happened to the one before, and collects the failures:

```rust
async fn deliver_seeds<F, Fut>(deliveries: &[Delivery], mut post: F) -> Vec<Undelivered>
where
    F: FnMut(SocketAddr, String, Vec<u8>) -> Fut,
    Fut: std::future::Future<Output = Result<(), RelishError>>,
```

The `where` clause says what the two type parameters must be. `F` is anything callable that takes an address, a fingerprint and the seed's bytes, and returns an `Fut`. It's `FnMut` rather than `FnOnce` because it's called once per machine and may change what it captured. `Fut` is any future that resolves to a `Result`. In Rust, calling an async function returns a future, a value describing work that hasn't run yet, so a function handed some async operation has to name both the callable and the future it returns. Go would take a `func(...) error` and be done. The real command passes `|address, fingerprint, seed| async move { post_seed(address, &fingerprint, seed).await }`. The `async move` block takes ownership of what it uses, so the future doesn't borrow the closure's arguments, which are gone once the closure returns. A test passes a closure that records each address and fails for one of them, then checks the machine after it still got its seed.

Once every post has had its go, the command still adopts the cluster's context, even if node 1 was the one that failed, so relish already points at node 1 when a retry reaches it. Then it exits non-zero, naming each machine and why, and says what to run:

```
2 machines didn't get their seed:
  home-2 (d8:9e:f3:12:34:57 at 192.168.1.52): 192.168.1.52: connection refused
  ...
Their seeds are still in the cluster directory. Once the machines answer, send them again with:
  relish machines claim /Users/you/home-cluster 192.168.1.52 192.168.1.53
```

That command had to start working, too. Without `--create`, `machines claim` adds machines to a running cluster, and `plan_additions` refuses a MAC the fleet already has. So `split_known` now sorts the machines first. One that `fleet.json` already lists is sent the seed already written for it, unchanged, join token and all. Only the rest are added. A fleet machine that answers at a different address is refused, because its seed names the old one. relish still tries to open join windows, but when it's only sending seeds again it carries on without them: node 1 may be among the machines, and then there's no cluster yet to ask.

"Unchanged, join token and all" turned out to be one fix too few. A join token lasts `--ttl`, an hour by default, counted from `create`. A machine that was down for a morning came back to a seed whose token the cluster had stopped accepting, and the retry the error message recommended failed again, this time at enrolment, where the operator sees it last. So before a seed is sent again, `refresh_resent` asks the running cluster for a new token bound to the same node and rewrites the seed with it. `with_join_token` parses the tarball, swaps the one field and writes everything else back as it was. Node 1's create seed has no token, so it goes as it is and the cluster isn't asked. When there's no cluster to ask, because node 1 is among the machines that missed out, relish looks up the old token's expiry in `secrets/security-bootstrap.json`, the initial state `create` wrote. If the token is still good, the seed goes as written. If it has expired, relish doesn't send a seed that's bound to fail: it reports that machine as undelivered, gives the time the token expired, and tells the operator to run the command again once node 1 is up.

The real command hands `refresh_resent` a closure that borrows one client for every machine:

```rust
|node, seed| {
    let client = &client;
    async move { bare_metal::refresh_join_token_with(client, &node.name, &seed, ttl).await }
}
```

`async move` moves what it uses into the future, and we want the node and seed path moved but the client only borrowed. Writing `let client = &client;` first makes the thing that gets moved a reference, which is cheap to copy. Without it, `move` would try to move the client itself into the first future, and the second call of the closure would find it gone. The tests pass closures that either succeed or fail with "connection refused". The time is a parameter too, so a test can ask what happens two hours later without waiting two hours.

The Wyse lab's first real claim found the last gap (#2146). `claim` printed `relish now talks to this cluster` the moment node 1 had its seed, and the very next `relish nodes` failed with "connection refused": node 1 still had to unpack the seed and start bun. A few seconds later everything answered. On a 3040 that's a few seconds; on slower hardware, or for machines that still have to join through node 1, longer. So `claim` now waits before it returns, up to three minutes, asking the cluster's `/v1/cluster/nodes` once a second until every machine whose seed arrived is listed alive, and printing `home-1: up` as each one is. A machine that's still starting at the end isn't a failure: its seed arrived. `claim` names it, says `relish nodes` will list it once it's up, and exits 0. The wait asks the new cluster with a client built from the context `create` wrote, not the one relish adopted, so it works even when another cluster's context was kept. `wait_for_claimed_nodes` takes the "which nodes are alive?" question as a closure, like `deliver_seeds`, so a test answers "connection refused", then nothing, then one node, then both, on a paused clock (`#[tokio::test(start_paused = true)]`), and three minutes pass in no time.

That same lab run found the context's other trap (#2162). The Mac already had a context from an earlier cluster, and that cluster's directory had since been deleted. `claim --create` saw another cluster's context in the way, kept it, and printed three `export` lines. The next `relish nodes` said:

```
error: API error (status 0): No such file or directory (os error 2)
```

Nothing in that line is true except the last part. No API answered, and the error names neither the context nor the file. relish keeps the token inside `context.json`, but only a path to the CA certificate, and the certificate lived in the deleted directory. Building the client failed reading it. `BunClient` doesn't fail at that point: it keeps the reason and returns it from the first request, so a command that never talks to the cluster isn't stopped by a broken one. That deferred reason went out as `RelishError::ApiError { status: 0, .. }`, the variant for "the agent answered with an error".

There are two fixes. The first is an honest error. A client relish couldn't set up now fails with `RelishError::ClientConfig`, which prints its reason as it is, and the reason for a missing CA is its own variant, `ContextFileMissing`, holding the context file, the cluster it was for and the missing certificate:

```
error: the relish context for bare-metal/lab can't be used: its CA certificate /Users/you/lab/root-ca.crt is gone. If that cluster is gone too, remove /Users/you/.reliaburger/context.json so relish goes back to the local default, or create a new cluster with `relish setup` or `relish machines claim --create`, which replaces it. ...
```

`relish agent` maps both to `no_endpoint`, so an agent driving relish sees a configuration problem rather than an API error with no status.

The second fix stops keeping a context nothing can use. `LocalContext::missing_file` returns the CA path when it no longer exists, and `LocalContext::save` now returns `Result<Option<ReplacedContext>, RelishError>`: it still refuses to overwrite another cluster's working context, but it replaces one whose certificate is gone and hands back what it replaced. `adopt`, which `cluster create --bare-metal` and `machines claim --create` both call, checks first, so a working context is kept as before and a dead one is replaced, and the report says so:

```
relish now talks to this cluster (node 1, https://192.168.1.51:9117).
It replaced the context for bare-metal/lab, which no longer worked: /Users/you/lab/root-ca.crt is gone.
```

`relish setup` refused a dead context too ("another cluster owns the active context"), so it got the same check. Only a *missing* file counts. A certificate relish can't read for another reason, say a permissions slip, still marks a context someone may want back, so relish keeps it and says what it couldn't read. `adopt` became a thin wrapper around `adopt_at`, which takes the context's path, because the default path comes from `RELIABURGER_HOME` and changing the environment in a test races every other test in the process. The three tests for `adopt_at` cover no context, a working one (kept) and the lab's case, a context whose cluster directory is gone (replaced, with the line above). In `local_context.rs`, `a_context_whose_ca_is_gone_says_which_context_and_file_and_what_to_do` checks the new error names the cluster, the file and `relish machines claim --create`, and never says "status 0".

### One endpoint is a single point of failure

The 0.3.2 lab found the next one (#2241) the moment we pulled a power cord. The node we pulled, wyse-1, led the council and was also the node relish's context named. wyse-2 won the election in a couple of seconds, term 1 to 2, exactly as Raft promises. And for the next minute and a half, until wyse-1 came back, every `relish nodes` and `relish council` printed this:

```
error: cannot reach the bun agent at https://10.77.0.11:9117: no answer before the connect timeout; the host may be down, or a firewall may drop packets to that port
```

The cluster was fine. relish wasn't. A context held one `endpoint`, and that was the end of relish's knowledge of the cluster. So the one moment an operator most wants to watch, a failover, was the one moment relish went blind. A council of three that survives losing any node is worth very little if the tool you drive it with can't.

The fix keeps `endpoint` (node 1, the one relish asks by default) and adds two fields to `LocalContext`:

```rust
#[serde(default, skip_serializing_if = "Vec::is_empty")]
pub other_endpoints: Vec<String>,
#[serde(default, skip_serializing_if = "Option::is_none")]
pub last_answered: Option<String>,
```

`#[serde(default)]` lets a file without the field load with an empty `Vec` or `None`, and `skip_serializing_if` leaves it out of the file when there's nothing to say, so a laptop cluster's context, which reaches the cluster through one forward, looks exactly as it did. That isn't a compatibility shim: we keep none before 1.0. It's just what "optional" means in serde. A 0.3.2 context still loads and lists one node; the manual says how to add the rest.

`bare_metal::context` fills `other_endpoints` from `fleet.json`, every node after node 1, and `relish setup --ssh` from every machine it set up. Machines added later go in too: `bare_metal::add`, behind both `machines claim` without `--create` and `image seed`, calls `refresh_context_at`, which rewrites the list from the fleet when the saved context is this fleet's cluster's, and leaves any other cluster's alone.

Picking a node happens where the client is built. `BunClient` has about a hundred request methods, each formatting its own URL from `base_url`, so retrying inside every one of them would mean touching all of them. Instead `LocalContext::connect` chooses the endpoint once, before any request:

```rust
pub fn choose_endpoint(
    &self,
    mut probe: impl FnMut(&str) -> Result<(), super::UnreachableCause>,
) -> Result<EndpointChoice, RelishError> {
```

`impl FnMut(&str) -> ...` in argument position means "any closure or function the caller likes that takes a `&str`"; the compiler makes one copy of `choose_endpoint` for each type it's called with, so there's no indirection. `FnMut` rather than `Fn` because a test's probe records what it was asked, which mutates its captured state. In production it's `probe_endpoint`, which opens a TCP connection with `TcpStream::connect_timeout` and a 1.5 second limit. A node on the same LAN answers in a millisecond; one with no power never does. `endpoints()` orders the candidates: the one that last answered, then node 1, then the rest. A context with one endpoint isn't probed at all, so nothing changes for it.

A TCP connect proves only that something listens. It doesn't prove the node belongs to our cluster, and it doesn't need to. The command's real request still does the TLS handshake against the cluster's CA, with the same token, so a node that answers with a certificate the CA didn't sign fails the command as before. relish never goes looking for a node it trusts past one it doesn't. Only a node that refuses, or never answers, gets passed over. The suite test `a_node_signed_by_another_ca_is_refused_not_passed_over` holds that line.

When none answer, the error says so and names every endpoint it tried. That needed one more change. A `BunClient` that can't be used keeps its reason and returns it from the first request, and that reason was a `String`, which can only become `RelishError::ClientConfig`. It's now a small enum, `Unusable`, whose second variant carries the attempts, so the first request returns `RelishError::NoEndpointAnswered` and `relish agent` maps it to the `unreachable` code, like a single dead endpoint:

```
error: cannot reach the cluster: none of the context's 3 endpoints answered
  https://10.77.0.11:9117: no answer before the connect timeout; ...
  https://10.77.0.12:9117: connection refused; ...
  https://10.77.0.13:9117: connection refused; ...
```

When relish does pass over a node, it says which ones on stderr and which node it used, and `remember_answered` writes that node to `last_answered`, under the context's lock, only if the file still holds the same cluster's context. So only the first command after a node dies pays the 1.5 seconds. Remembering is best effort: a context that's busy just costs the next command the same wait. The registry and ingress forwards follow the API: a bare-metal context points them at node 1's address, which is just as dead, so a forward on the old node's host moves to the host that answered.

The unit tests in `local_context.rs` drive `choose_endpoint` with a probe closure: three endpoints with the first down still answer, and the probe stops at the first that does; none up gives an error listing all three; one endpoint is never probed; the remembered endpoint goes first and is ignored once it's no longer listed. One test uses the real probe against a port that refuses and one that listens. `tests/suite/context_endpoints.rs` runs the real `relish nodes` against a context whose first node refuses and whose second is a TLS stand-in for the cluster, and checks the warning, the answer and the remembered node, then that the next command says nothing. And `make test-cluster` has the lab's case in `cluster_failover.rs`: three wired nodes, the context's first node the leader, killed; the context passes over it, and the node it picks names the new leader.

One client didn't follow along (#2304). `relish mcp`, started from an admin context, makes the agent a read-only token of its own with an admin client, and it built that client once, at startup, on whichever node answered then. Each tool call builds its own client through `BunClient::local`, so the agent's reads fell over, but making or replacing the token kept asking the node `relish mcp` had started on, and printed no warning. Building the admin client for every call would put a probe in front of every tool call that only reuses the stored token, which needs no network at all. So `Managed` keeps the client behind a `tokio::sync::Mutex`, along with the path of the context it came from, and builds it again only when a token request comes back unreachable:

```rust
if matches!(obtained, Err(CredentialError::Unreachable(_)))
    && let Some(admin) = self.rebuild_admin().await
{
    obtained = credentials::obtain(/* the same arguments, the new client */).await;
}
```

`if ... && let Some(admin) = ...` is a *let chain*, new in Rust 2024: the pattern only binds if the condition before it holds, and the body runs only if both do. `rebuild_admin` reads the context again and goes through the same `connect` and `report_fallover` as every other command, inside `spawn_blocking` because the probe blocks. So the warning appears on stderr, which is safe for `relish mcp` since only stdout carries the protocol, and the node that answered is remembered. When no node answers, it returns `None` and the caller keeps the original unreachable error. The test starts two TLS stand-ins that make tokens, builds `Managed` while both are up, stops the first, and asks for a token: it must come from the second node, and the context must remember it.

### Variables that outlive their cluster

The 0.3.5 lab found the context's third trap (#2595), and this one wasn't in the code at all. A claim went well and printed `relish now talks to this cluster (node 1, https://10.77.0.11:9117)`. The next `relish nodes` said `401 invalid token`. The shell still exported `RELIABURGER_ENDPOINT`, `RELIABURGER_TOKEN` and `RELIABURGER_CA_CERT` from an earlier cluster, and the variables beat the context, as the reference says they do. relish had told the truth about the context it saved, and then ignored it. Unsetting the three fixed everything.

Nothing there is a bug in the precedence rule: a variable is how a script or an MCP client points relish at a cluster, and it has to win. The bug was that relish knew, at the moment it saved the context, that it wasn't going to use it, and said nothing. So the fix is mostly about saying things. It lives in a new module, `relish::overrides`, whose core is a struct of three options:

```rust
pub struct Environment {
    pub endpoint: Option<String>,
    pub token: Option<String>,
    pub ca_cert: Option<PathBuf>,
}

pub fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Self {
```

`from_process` is just `from_lookup(|name| std::env::var(name).ok())`. Tests pass a closure over a fixed list instead. The process's environment is shared by every test in the binary, and `std::env::set_var` is `unsafe` in Rust 2024 for exactly that reason: another thread may be reading it. Taking the lookup as a parameter means no test ever needs to touch it. `Environment` deliberately has no `Debug`, like `LocalContext`, so a stray `{:?}` can't print the token.

The interesting method is `overriding(&self, context)`: the variables that are set *and* name something other than what the context holds. A `RELIABURGER_ENDPOINT` that is one of the context's nodes, the context's own token or its own CA file overrides nothing, so it isn't worth a warning. Endpoints are compared as URLs by `LocalContext::lists_endpoint`, so `https://10.77.0.12:9117/` is node 2 and not a stranger.

That list feeds three messages. Every command that saves a context (`machines claim`, `cluster create --bare-metal`, `setup --quickstart`, `setup --ssh`, and `machines claim` adding nodes) warns on stderr, and puts the same line in `warnings` for `-o json`:

```
warning: RELIABURGER_ENDPOINT, RELIABURGER_TOKEN and RELIABURGER_CA_CERT are set in this shell and relish uses them in place of the context it just saved; run `unset RELIABURGER_ENDPOINT RELIABURGER_TOKEN RELIABURGER_CA_CERT` to use the new cluster
```

The list of names is built with a slice pattern:

```rust
match names.as_slice() {
    [] => String::new(),
    [only] => (*only).to_string(),
    [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
}
```

`[rest @ .., last]` matches a slice of any length with at least one element, binds the last one to `last` and everything before it, as a slice, to `rest`. The arms are tried in order, so by the third one there are at least two. Go would index `names[len(names)-1]` and hope the length check above it is right; here the compiler checks that the three arms cover every length.

A 401 is the second place. When the cluster refuses the token and variables override the context, `report` in the `relish` binary adds a line naming them as the likely cause, and `relish agent` puts the same text in the error's `hint`. To know which variables a *flag* beat (`--token` makes `RELIABURGER_TOKEN` irrelevant), `main` records the environment once, after the flags, in a `std::sync::OnceLock`, the same way it already recorded `--token` and `--endpoint`. A `OnceLock` is a cell that can be written once and read from any thread after that, without a lock on the read. `main` works out the hint there and then, context file and all, because the 401 often surfaces deep inside async code, and the blocking-call rule from chapter 15 won't let that code read a file (our first draft read the context at the moment of the error, and the rule listed fifteen async callers). It has a useful side effect too: a test process never calls `main`, so the cell stays empty and the hint is off, and the snapshot of a 401 envelope doesn't change with whatever the developer's shell exports. The third place is `relish wtf`, which gained an `environment` check. It reads this machine, not the cluster, so it isn't evidence `collect` gathers: `wtf` adds it to the report `diagnose` made, through `check_environment`, and only the CLI's `wtf` runs it. `relish status` and `relish agent upgrade-check` run the cluster checks without it, so a variable you exported on purpose doesn't turn their answers into warnings.

The lab found a second problem in the same session. With only `RELIABURGER_ENDPOINT` set, relish sent no token at all, and the server's `missing authorization header` read like a server bug. The old rule was "an explicit endpoint doesn't borrow the context's credentials", and the reason for it is sound: the context's token is an admin token for one cluster, and sending it to whatever host a variable names would hand it to a stranger. But the rule was broader than the reason. Naming node 2 of the context's own cluster, say because node 1 is down and you want that node and no other, is still the cluster that issued the token. So `default_local` now asks the context first:

```rust
if let Some(context) = context.filter(|context| context.lists_endpoint(&endpoint)) {
    return context
        .client_at(&endpoint, resolve_token().as_deref(), resolve_ca_cert().as_deref())
        .unwrap_or_else(|error| Self::unusable(&endpoint, None, error.to_string()));
}
```

`Option::filter` keeps the `Some` only if the closure says yes, so the body runs only for a context that lists this endpoint. `client_at` builds the client with the context's token and CA unless the flags or variables give their own, and it doesn't probe: you picked the node. Any other endpoint keeps the old rule, and gets no token unless you give one.

We considered failing up front instead, the moment an endpoint outside the context has no token. It's simpler to explain, and it's what the issue suggested. But a standalone node in its bootstrap window answers requests with no token, and the documented first run (`relish --endpoint http://127.0.0.1:9117 status`) depends on that. Failing before the request would break it for anyone who also had a context. Sending nothing is just as safe, since no token goes anywhere it shouldn't, so relish sends nothing, and when the cluster answers 401 the error says exactly what the up-front check would have:

```
error: API error (status 401): missing authorization header
RELIABURGER_ENDPOINT is set but no token is: set RELIABURGER_TOKEN or unset RELIABURGER_ENDPOINT
```

`RELIABURGER_CA_CERT` also learned that an empty value means unset, as the other two did in #1695; it was the one variable still read with `var_os` and no blank check.

The tests follow the layers. `overrides.rs` checks that blank variables count as unset, that the lab's three variables all override a context and that values naming what the context holds override nothing, that a flag takes its variable out, and the exact wording of the warning and both 401 hints. `bare_metal.rs` runs `adopt_at` with the lab's environment and checks the warning is in `warnings` and the JSON but not in the stdout report, and that a kept context gets none. `local_context.rs` checks `lists_endpoint` against a trailing slash, another port and `http://`, and that `client_at` refuses a node outside the context. `tests/suite/context_endpoints.rs` runs the real binary against TLS stand-ins: an endpoint naming the context's node 2 gets the token and CA and isn't probed; an endpoint outside the context gets a 401 from a stand-in that would have accepted the context's token, which proves none was sent, and the error says so; and a token left from another cluster is named in the 401, unless `--token` beat it.

## A screen with no login

On the Wyse lab's first evening the monitor was the only view of a node that didn't need the laptop, and it showed five lines: name, cluster, address, MAC, and whether bun answered. When a node misbehaved, the next step was always the laptop. So the console grew into a dashboard (#2150), with six tabs: status, metrics, workloads, the cluster, versions and logs.

### Reuse the pattern, not the views

`relish tui` (chapter 13) already has an app loop, a reducer and a test harness, and the plan said to reuse it. We reused the *pattern* and the pieces underneath it, and gave the console its own small state and views. The TUI's views are about a cluster seen from a laptop: lists of apps, a kill key, a scale prompt, a command palette. The console has none of that and must never have the kill key. (It does have a game where shooting an invader can kill an instance, but only once a cluster admin has said so in the council, and through Smoker like any other fault: chapter 8, "Space invaders with live ammunition".) Bolting a "console mode" onto `TuiApp` would put an `if console` into every view. What the two do share, they share for real: `section_lines` and `assess` (the lines `relish status` prints), `run_wtf`, `council_view::survey`, `BunClient`, and the summary fixtures the TUI's snapshot tests already use.

The console lives in `src/appliance/console/`, in six files:

- `state.rs`: `ConsoleState` and the reducer, `ConsoleState::update(Msg)`;
- `view.rs`: `render(frame, &state)`, and every snapshot test;
- `invaders.rs`: the hidden seventh tab's game, where things are and what a key does;
- `local.rs`: what the machine says without bun (versions, `/proc`, the journal);
- `remote.rs`: what bun says, through relish's client;
- `mod.rs`: the event loop and the pollers.

### The reducer, again

If you skipped chapter 13: a ratatui program redraws the whole screen from its state on every frame. There's no widget tree that lives between frames, as there would be in GTK or a browser's DOM. Each frame, `render` builds `Paragraph`s and `Block`s, ratatui draws them into a buffer of cells, and compares that buffer with the previous frame's. Only the cells that changed go to the terminal. That's *immediate mode*, and it makes the state the only thing worth testing.

So every input is a message:

```rust
pub enum Msg {
    Key(KeyEvent),
    Tick(u64),
    Local(LocalStatus),
    Summary(Result<ClusterSummary, String>),
    Wtf(WtfCheck),
    // ...
    Logs(Result<Vec<String>, String>),
}
```

A Rust `enum` is a tagged union, like a C `union` with the tag built in, or a Go interface whose implementations the compiler knows all of. `Result<ClusterSummary, String>` is "a summary or an error message", carried as data, because a failed fetch is something the screen shows, not something to unwind the program over. `update` is one `match`, and the compiler refuses a `match` that forgets a variant, so a new message can't silently do nothing.

Each panel's answer lands in a `Fetched<T>`:

```rust
pub struct Fetched<T> {
    pub value: Option<T>,
    pub at: Option<u64>,
    pub error: Option<String>,
}
```

`<T>` makes it generic: one struct for the summary, the workloads, the council and the logs. A failure records the error and keeps the last good value, so a panel says `can't refresh the workloads: no answer within 10 s (showing 15:06:40)` above the list it still has, rather than going blank whenever the network hiccups.

### Laying out a screen

The screen is four rows: a header, the tab bar, the current tab, a key line.

```rust
let [header, tabs, body, footer] = Layout::vertical([
    Constraint::Length(1),
    Constraint::Length(1),
    Constraint::Min(3),
    Constraint::Length(1),
])
.areas(frame.area());
```

`areas` returns an array whose length is the number of constraints, checked at compile time: ask for four areas and bind three names and it doesn't compile. That's a *const generic*, a type parameterised by a number, like `[Rect; 4]`. Go has nothing like it (a slice's length is a run-time fact); C++'s `std::array<T, N>` is the nearest relative.

Each tab is a function from the state to `Vec<Line<'static>>`. A `Line` is a row of `Span`s, each a piece of text with a style. The `'static` lifetime says the lines own their text, so they don't borrow from the state and outlive nothing they shouldn't. That costs a few string copies per frame, and buys views that never fight the borrow checker.

### The Linux console

tty1 isn't a terminal emulator. It has 16 colours and the kernel's font, which covers the PC's old character set and little else. So `view.rs` uses only ASCII, box drawing and the full block `█`. The history under each gauge is ASCII too, one character per sample from ` .:-=+*#`, where a laptop TUI would use braille or eighth-blocks. The colours are the eight named ones, never RGB. A test renders every tab and fails on any other character, which is how the old fallback's `…` got caught: it isn't in the font.

Every state with a colour has a word too. The current tab is in brackets as well as reverse video, and bun is `running` or `not answering` as well as green or red. That's for a monochrome monitor, a photo of the screen, and `/dev/vcs1`, which the CI tests read and which carries no colour at all.

Two more things are different on a VT. There's no alternate screen, so nothing is restored on exit, and nothing needs to be. And kernel messages print straight onto tty1. ratatui only rewrites cells it thinks changed, so a kernel line over a cell the dashboard didn't touch would stay. So every ten seconds the console clears the screen itself and starts a new `Terminal`, whose blank last frame matches the blank screen, so the next frame writes every cell.

That's not `terminal.clear()`, though the first version used it, and the first CI boot showed why not. `clear()` remembers where the cursor was: it writes `ESC [ 6 n`, which asks the terminal to type back the cursor's position, and waits for the answer. On tty1 under systemd the answer never came within crossterm's two seconds, `clear()` returned an error, and the console exited before drawing anything, every five seconds, while the screen kept showing the boot's kernel messages. The unit tests couldn't see it: `TestBackend` answers every question at once. The console now asks the terminal nothing. It builds its `Terminal` with a fixed viewport, `Viewport::Fixed`, sized from `TIOCGWINSZ` on the very device it draws on, an `ioctl` that returns the console's columns and rows without a round trip through the keyboard. crossterm's own size query would look at `/dev/tty` or standard output instead, which the keyless fallback below has neither of. The `unsafe` block around the `ioctl` is the first in the console. Its `// SAFETY:` comment says what makes it sound: the kernel writes one `winsize` into a struct we own, through a descriptor that's open for the call. And losing the keyboard (raw mode refused, or the key stream failing) now costs the keys, never the screen.

### Where the keys come from

The old console only wrote to `/dev/tty1`. A dashboard reads keys, so the unit now hands tty1 to the process as its standard input:

```ini
StandardInput=tty
StandardOutput=journal
StandardError=journal
TTYPath=/dev/tty1
```

`StandardInput=tty` also makes tty1 the process's *controlling terminal*, the one `/dev/tty` names. crossterm, which ratatui drives, reads keys and the screen size from standard input when it's a terminal, and the console draws on `/dev/tty`. Standard output stays the journal's: with `StandardInput=tty`, systemd would otherwise send it to the terminal too, and the launcher's install messages would vanish under the dashboard. `test_console_unit.py` pins all four lines. One bonus of `/dev/tty`: over `ssh -t`, the controlling terminal is your SSH session, so `bun appliance console` draws the dashboard on a laptop. There `q` quits; on tty1 nothing does. The console tells them apart by asking which terminal its standard input is (`ttyname`).

There's a third case, and the review caught it. bun upgrades itself, but the unit file belongs to the OS image. A node on a 0.3.0 to 0.3.2 image that has upgraded to this bun runs the new console under the old unit, with no standard input. Opening `/dev/tty` then fails with `ENXIO` (no controlling terminal), and a console that gave up there would restart every five seconds and show nothing. So `Mode` has three variants: `Kiosk` (tty1, keys, no quitting), `Session` (another terminal, `q` quits) and `ScreenOnly`, which draws on `/dev/tty1` the way the old console did and reads no keys. A screen without keys still beats a black one.

### Asking only for what's on screen

A Wyse 3040 has a four-core Atom, and bun is busy enough. So each source has a poller that asks only while a tab that shows it is on screen, and at once when one comes on, unless it asked within its interval anyway. Intervals follow cost: local reads every 5 s, the summary (which fans out to every node) every 15 s, and `wtf` (a dozen questions per node) every 5 minutes. `bun --version` runs again only when the binary's modification time changes, and the API client, which reads `master.key`, derives two tokens and sets up TLS, is built once and rebuilt only after a request fails.

```rust
struct Poller {
    every: Duration,
    wanted: fn(Tab) -> bool,
    tab: watch::Receiver<Tab>,
    cancel: CancellationToken,
    tx: mpsc::Sender<Msg>,
}
```

`fn(Tab) -> bool` is a plain function pointer, as in C. The `|tab| tab == Tab::Logs` passed for it is a closure that captures nothing, and Rust turns those into function pointers for free. A closure that captured something would need a generic or a `Box<dyn Fn>`, which we don't need for a question about the tab alone.

The event loop sends the current tab down a `watch` channel, which holds only its latest value: a poller that missed two tab switches wants to know where we are, not where we've been. In the poller, `*tab.borrow()` copies the `Tab` out in the same statement that borrows it. `Tab` is `Copy`, a few bytes, and the copy means the read lock the borrow holds ends right there (the rule from #1273). The loop itself is a `tokio::select!` over the cancellation token, the interval, and the tab changing. Each fetch races the cancellation token too, and has its own timeout inside (10 s for a request, 30 s for `wtf`, 5 s for a command), so no poller waits for ever.

The machine's load comes from a different kind of source. `sysinfo` reads `/proc` with ordinary blocking calls, and a CPU percentage is the difference between two readings, so the reader keeps state between samples. That's a plain thread, `std::thread::spawn`, sleeping two seconds between samples and handing each one to the async side with `blocking_send`. When the console goes, the channel closes, `blocking_send` fails, and the thread returns. Everything else that touches a file uses `tokio::fs`, `tokio::process` or `spawn_blocking`, which is what the blocking rule (chapter 15) checks.

### A tab the bar doesn't show

The game is a seventh `Tab` variant, `Tab::Invaders`, and an easter egg should stay hidden. So `Tab` has two lists: `ALL`, seven tabs in number-key order, and `SHOWN`, the six the tab bar draws and the arrows step through. `7` picks `ALL[6]`; `Tab` and the arrows step through `SHOWN`, and from the game they land on Status or Logs, as if it sat between the two. Inside the game the reducer offers each key to `game_key` first, which takes `h`, `l`, the arrows, space and `r`, and returns `false` for anything else, so `Tab` and the number keys still leave. The game itself is `invaders::Game`, with no ratatui in it: `fire` and `tick` change positions, and `take_kill` hands the event loop the kill a hit queued in kill mode. The loop sends it on a spawned task, so a slow bun never stops the screen, and the answer comes back as one more message, `Msg::KillAnswered`. The snapshot tests draw the game at 80 by 25 with kill mode off, and with it on after a refused kill.

### A read-only identity nobody has to make

The console has no login, so it can't carry a token a person made, and it shouldn't carry the service token, which is the cluster's own admin. The plan left two options: a root-only Unix socket, or a read-only token minted when the node is seeded. We took a third that needs no minting: derive it.

```rust
pub fn derive_console_token(service_token: &str) -> Result<String, TokenError> {
    let bytes = super::crypto::hkdf_derive_key(
        service_token.as_bytes(),
        &CONSOLE_TOKEN_SALT,
        "reliaburger-console-token-v1",
    )
    .map_err(|e| TokenError::GenerationFailed(e.to_string()))?;
    Ok(format!("rbrg_{}", hex::encode(bytes)))
}
```

The service token is already derived from the master key with HKDF, and every node holds it. `AuthState::new` derives the console token from it once, and the auth middleware accepts it as `__console`: read-only and unscoped, a principal no stored token can be named after. The console, running as root beside bun, reads `master.key` and takes the same two steps. HKDF is one-way, so the console token gives nothing towards the service token. Every node derives the same value, so `wtf`'s per-node checks work from the console as they do from a laptop. A Unix socket would have been as safe, but `wtf` and the council survey talk to every node over TCP, and a socket only reaches one.

The price is a limitation, and the manual states it. Nothing is stored, so nothing can be revoked: the token is valid on every node for as long as the master key is, which today is the cluster's life, since there's no master-key rotation. Only root on a node can derive it, and root there already holds the master key itself. It's accepted by the API's bearer middleware only. The dashboard login (`/ui/session`) and the registry check stored tokens and the service token, never this one.

Read-only also means `wtf` can't list tokens, which needs an admin. Counted as `relish status` counts it, every console would say `1 unknown` for ever, a permanent false alarm. So the console's `console_check` leaves out the sources only an admin can read (today just `tokens`) and counts the rest.

The console talks to its own bun at the node's LAN address, not loopback. The node's certificate names that address and never loopback (#1508), and the console checks it against the cluster's root CA from the identity directory. Only `/v1/health`, which is public and carries no token, goes to loopback without checking.

### Bun down, old screen

The Status tab asks one question first: does bun answer, and is the machine a node yet? If not, it's the screen the console always had, built only from local reads. That's the screen a boot, a fallback through three bad tries, or a claim needs, and it can't depend on the API it's reporting on. An unclaimed machine's key appears twice: on the `Claim key` line, which `claimed-pair.sh` greps out of `/dev/vcs1`, and in letters five rows tall from a 3 by 5 font in `bigtext.rs`, for reading from across a room full of Wyses.

### Testing a screen you can't see

ratatui's `TestBackend` is a terminal in memory. The tests draw a state into an 80 by 25 one, the Linux console's size, read the cells back as text, and compare them with `insta` snapshots: every tab, and the degraded states (bun down, no cluster yet, an unclaimed machine, a node gossip reports dead, a summary missing a node, a refresh that failed, `journalctl` missing). One more renders at 240 by 67, which is what a 1080p monitor gives the kernel's 8 by 16 font. A reviewer reads a snapshot diff as a screen, which is the point. `state.rs` tests the reducer (keys, scrolling, a failed fetch keeping its last value), and `mod.rs` checks that a poller doesn't ask while its tab is hidden and asks at once when it appears. In CI, `seeded-pair.sh` reads node 1's tty1 after the pair forms and waits for `Cluster HEALTHY` or a worse verdict: that line only appears once the console has reached its bun over TLS as `__console`.

That still only proved the first tab, the one nobody has to press a key for. Whether a key on tty1 reaches the console at all was left to the Wyse, and a console whose unit lost `StandardInput=tty` would have passed every test. Now `console_tabs.py` types on the VM's own keyboard through QEMU's monitor: `sendkey 4` is a key press on the emulated PS/2 or USB keyboard, which the kernel hands to tty1 like any other. After each of `2` to `6`, `1`, the right arrow and `1` again, it reads `/dev/vcs1` until the tab bar shows that tab in brackets, and for some tabs a word only real data puts there: `Raft` and `updates in` on the Cluster tab, `Kernel` and `runc` on Versions. It ends on tab 1, so the screen the machine normally shows is the last one tested. Its own tests run it against a fake monitor socket that redraws a screen file for each key, so a key the console ignores is a failure they can show.

The Cluster tab also gained a number the issue asked for and the summary didn't have: membership updates sent as well as received. Mustard's counters are `AtomicU64`s (chapter 2 met them) behind an `Arc`, which the gossip task bumps and the API reads without a lock. Every datagram leaves through one method, `MustardNode::send`, so one `fetch_add` there counts every update that went out. It runs only when the transport took the datagram: a local error, such as no route to the peer, means nothing left the machine, and counting it would make an isolated node look busy. A datagram lost on the wire still counts, since the sender can't know. So a node whose `out` keeps climbing while its `in` stands still is sending to peers it never hears back from, which points at the network or a firewall rule rather than at bun, and a node whose `out` stands still too can't send at all.

The first version of `console_tabs.py` read whatever the monitor sent after `sendkey` and took that as the key going in. A cold review pointed out that QEMU greets every client with a banner and a `(qemu) ` prompt before it reads anything, so that read only proved the socket was open. Running the helper against a real `qemu-system-aarch64 -monitor unix:...` showed the rest: QEMU echoes the command, prints any error, and prompts again. The helper now waits for the banner's prompt, sends the command, and waits for the next prompt, and any text between the echo and that prompt (`invalid parameter: nosuchkey`) fails the run. The fake monitor greets, echoes and prompts the same way, and one of its tests stays silent after the banner, which the old helper would have taken as success.

What none of this sees is a real monitor and keyboard: the font, the colours, a USB keyboard the firmware hands over, whether a 3040's framebuffer gives 80 columns or 240. That check is on the Wyse.

## A LAN on a laptop

We had no KVM machine and no spare PCs, only CI and one Apple silicon Mac without root. Everything had to run virtualised until the last step.

### CI boots every image

Each CI run boots what it built, with 2 GiB and a 7.25 GiB disk, like the Wyse. For a long time the disk was `truncate -s 8G`, and 8G means 8 GiB, about 1.3 GiB more than a Wyse's 8 GB eMMC really holds. Every test passed on space the hardware doesn't have. Now every QEMU test sources `image/tests/disk.sh`, which sets the size in one place and refuses an image that leaves no room for slot B, saying so. It never lets `truncate` shrink the disk image, which would silently cut it short and make the failure a confusing boot error instead. The pass condition is a line on the serial console, not a process exit code:

```bash
while [ $(( $(date +%s) - start )) -lt "$deadline" ]; do
  if grep -q "reliaburger: bun healthy" "$log" 2>/dev/null; then result=pass; break; fi
  if grep -q "reliaburger: bun not healthy" "$log" 2>/dev/null; then result=fail; break; fi
  if ! kill -0 "$qemu" 2>/dev/null; then result=exited; break; fi
  sleep 5
done
```

x86_64 runs under KVM and reached bun in 9 to 16 s across runs. GitHub's arm64 runners have no `/dev/kvm`, so aarch64 runs under TCG, QEMU's pure software emulation, with `-cpu max,pauth-impdef=on` (QEMU's own pointer-authentication algorithm, much cheaper to emulate than the architected one) and a 20-minute deadline. It reached bun at 167 s kernel time. Slow, but it would have caught the stubble kernel before the Mac did, which is why we added it. A second x86_64 test netboots a blank disk through QEMU's built-in DHCP and TFTP, installs, and boots the result.

### The Mac lab

Apple silicon runs aarch64 guests at native speed under HVF, so day-to-day testing was aarch64. The plan was socket_vmnet, a root service giving QEMU processes a shared network. The Mac had no root. So the lab builds its own LAN out of QEMU:

```
Mac ── ssh 127.0.0.1:2222 ──> server VM (Ubuntu 26.04 arm64, HVF)
                               ├─ wan: QEMU user network (internet, NAT for the lab)
                               └─ lan ─┬─ br0 192.168.105.1   the "home router": dnsmasq,
                                       │                       addresses only, NAT out of wan
                                       └─ netns nb 192.168.105.2  the netboot server: dnsmasq as
                                                                  ProxyDHCP and TFTP, HTTP on 8080
QEMU hub 0 (inside the server's QEMU) ── 40 unix-socket slots ── nodes and virtual Wyses
```

The server VM's own QEMU process holds a hub, a virtual Ethernet segment, with a unix-socket port for each client. Inside the VM, a bridge plays the home router: dnsmasq handing out addresses only, with reservations by MAC because bun's `bootstrap_peers` need literal IPs. A separate network namespace, a second network stack inside the same kernel, plays the netboot server at .2 with the proxy config we saw earlier. Two DHCP servers on one wire, one giving addresses and one giving boot files: the exact situation a real home LAN presents.

One more workaround. Homebrew's aarch64 firmware can't network-boot under HVF on an M1 (it finds no random number generator, so its network stack never loads). The aarch64 nodes start our iPXE directly with QEMU's `-kernel`, the virtual equivalent of an iPXE USB stick. Firmware PXE still gets exercised, under TCG, by the virtual Wyse.

### Five at once, and the tour

```sh
for n in 1 2 3 4 5; do ./rbnode.sh $n install fresh & done; wait
```

Five aarch64 nodes, blank 10 GB disks, 2 GiB each. Each took its address from the router and its boot script from the proxy, and all five were installed in 42 s. No installer used more than 32 MiB of anonymous memory, and `MemAvailable` stayed above 1359 MiB.

Forming the cluster needed configuration, and the appliance has no login. The spike passes it as a systemd credential: a small blob that the firmware hands to PID 1, here through QEMU's `-smbios type=11`. `reliaburger-seed.service` picks it up with `ImportCredential=reliaburger.seed` and unpacks a tarball of `node.toml`, the master key and the node's identity into `/etc/reliaburger`, once. On real machines, a script called `apply-seed` looked for a USB stick labelled `RBSEED` instead (bun does this now, as [Becoming a node](#becoming-a-node) describes). Node 1 was healthy 7.7 s into its seeded boot, the four joiners (enrolled with `relish join` from the server VM) at 17 to 23 s, and all five became council voters.

Then the tour, the manual's five-minute walk through Reliaburger (`relish manual tour`): apply podinfo, ingress on two nodes, `relish path` through the eBPF service map, a 300 ms netem delay that `path` duly measured at 300 ms, `fault kill` and the restart, and a node "powered off" by killing its QEMU (four of four left alive, council healthy, replicas rescheduled). Power it back on and it rejoined: five of five, and `relish wtf` showed 12 OK and no warnings. Only `relish dashboard` was skipped, because it opens a browser and `relish` was running headless on the server VM.

### The virtual Wyse

The Wyse 3040's Atom has SSE4.2 and AES-NI but no AVX. The virtual Wyse is x86_64 under TCG with `-cpu Westmere`, which matches that, so any accidental AVX dependency in our binaries shows up before the hardware stage. It goes through the whole real path: OVMF's firmware PXE, the ProxyDHCP, our iPXE, the installer. It installed in 29 s, and the same QEMU process then booted the disk and reached `bun healthy` at 62 s kernel time. No AVX problems.

### Taking the scaffolding down

Before relish could do any of this, shell scripts did. `image/tools/` held the bare-metal preview: `netboot-server.sh` glued dnsmasq to Python's `http.server`, `seed-fleet.sh` packed seeds, `node-toml.py` wrote each node's config, and `seed-admin`, a separate little Cargo project, hashed an admin token into the security bootstrap. Its first build took eight minutes. The lab had its own copies too: `seed-node1.sh` and `seed-joiner.sh`, which enrolled each joiner by hand from the server VM.

Scaffolding is useful right up to the moment it disagrees with the building. Every one of those scripts now has a relish command that does the job and is tested in CI: `relish netboot` serves, `relish cluster create --bare-metal` and `relish image seed` write seeds, and `relish machines claim` sends them over the network. Two ways of doing the same thing would drift, and people would follow whichever one they found first. So the scripts went. The lab now forms its cluster with `seed-lab.sh`, which is little more than a `relish cluster create --bare-metal` naming each VM's MAC and reserved address. The joiners carry join tokens and enrol by themselves on their first boot, just as a Wyse does.

Three things stayed, each for a reason we could write down:
- `make-seed-stick.sh` turns the `stick/` directory relish writes into a FAT disk image for QEMU. relish writes the seeds, not filesystems, and on a real machine you'd just copy the folder onto a stick.
- `fleet-measure.sh` samples memory, zram, eMMC writes and temperature over SSH for the Wyse lab's 24-hour run. No relish command reads those numbers yet, so it moved into `image/lab/`, without the code that read `seed-fleet.sh`'s old fleet list.
- `os-stage` stages an OS update by hand. bun does it for real now, but the Wyse runbook's fallback test deliberately stages a broken image underneath bun, and that needs a tool that isn't bun.

One idea went without ever being built: `relish netboot --node`, a node serving the netboot for the rest of the fleet. The lab doesn't need it, and a feature nobody needs is a feature nobody tests.

Deleting code is easy; keeping it deleted takes a test. `image/tests/test_retired_tools.py` walks the repository and fails if anything but the history (this book, the plans and the qualification records) still names a retired script, so a stale README line or a lab script reaching for `image/tools/` breaks the build rather than a lab day.

### From a run sheet to a lane

The QEMU lab proves what it can, and then three real Wyses prove the rest. For the first month that was a shell script on the maintainer's laptop, `~/wyse-lab/run-lab.sh`: reinstall the units, claim them, then chaos, the fallback cases, a cable pull, an OS update, reboots, drills, a power pull, a network cut and a soak. It worked, but seven of its steps stopped and waited for a person to pull a plug or type a `pfctl` command, and its findings stayed in a results folder until someone wrote them up. Every release cost an afternoon of the maintainer standing next to a switch.

In 0.4.1 it moved into the repository as `image/lab/run-lab.sh`, the release gate's hardware lane (#2656). Three things changed.

First, the lab's own facts left the script. The MACs, addresses, the router and the adapter's name used to be literals; now they're in `lab.toml`, which git ignores, with a committed `lab.example.toml` beside it. Bash can't read TOML, so a small Python helper, `hardware/labconf.py`, checks the file and prints shell assignments that the script `eval`s:

```bash
conf=$("$PY" -I "$HW/labconf.py" shell "$CONFIG") || exit 2
eval "$conf"     # NAMES=(wyse-1 wyse-2 wyse-3), IPS=(...), POWER_PLUGS=(...)
```

`eval` on generated text sounds risky, so every value goes through Python's `shlex.quote`, and a test feeds it a `$(touch pwned)` to prove nothing runs. The helper refuses a missing, partial or misspelled file and lists every problem at once, before any step touches a machine.

Second, the hands came out of the loop where they could. A cheap Tuya smart plug on each unit's power, switched over the LAN with its local key, does the power pull. A second plug on a little switch between one unit and the lab's switch does the cable pull, or, on a router that can do it, a port going down. The network cut was always a `pfctl` command the person typed; now the script runs it, in an anchor of its own, and hands pf's reference back with `pfctl -X` afterwards. If the lane stops half way, an `EXIT` trap switches the plugs back on and lifts the cut. Where `lab.toml` names no plug, the step asks a person as before. Starting netboot (it wants sudo in a terminal of its own) and looking at the console still need someone.

Third, it writes its own record. Each check appends a `pass` or `fail` line to `results/verdicts.tsv`, and the last step turns those, and the step markers, into `docs/qualification/DATE-vX.Y.Z-hardware.md`. A lane with a record counts as the gate (the maintainer's decision of 5 December 2026), so the hardware now gets the same treatment as a CI job.

The script also keeps three lessons from its first full runs. A fresh appliance keeps SSH off until it's claimed, so "did the install finish?" is answered by `relish machines` listing the unit, not by SSH. Boot logs are matched from a line count taken before each action, never by clock time. And no check pipes into `grep -q`:

```bash
set -o pipefail
relish nodes | grep -q "wyse-1 .* alive"   # can fail on a match
```

`grep -q` exits as soon as it finds a match. If `relish` is still writing, its next write hits a closed pipe and it dies of `SIGPIPE`, and with `pipefail` the whole pipeline reports that failure. The check fails because it succeeded. Capturing the output first (`out=$(relish nodes)`, then `grep -q ... <<<"$out"`) removes the race.

The one step that can do real damage is the install, which wipes every disk it netboots. On 5 December a restarted netboot, from a script written for the morning's install, wiped the council's leader in the afternoon. So only the install step writes the wiping script, only after `LAB_CONFIRM_WIPE` names the lab or someone types `wipe <lab name>`, and both the step and the script refuse once the lab is marked installed. A test reads the run sheet and fails if any other function asks for a wipe.

## What bit us

Most of the spike's time went into bugs that no amount of documentation would have predicted.

### Stubble

The x86_64 image booted first time. The aarch64 one, on the Mac, got as far as systemd-boot and stopped: `pe_kernel_check_no_relocation: Inner kernel image contains base relocations, which we do not support`.

On Ubuntu 26.04 arm64, the `vmlinuz` file isn't a kernel. It's Canonical's *stubble*, an EFI stub that picks a devicetree from 34 embedded ones and then starts the real kernel, which it carries in its own `.linux` section. mkosi didn't recognise stubble as a wrapper and embedded the whole thing as our UKI's kernel, and systemd-stub refused it. The fix unwraps it before mkosi builds the UKI. It's Python, using `pefile` to read the Windows PE format that all EFI binaries use:

```python
for kimg in sorted([*root.glob("boot/vmlinuz-*"), *root.glob("usr/lib/modules/*/vmlinuz")]):
    if kimg.is_symlink():
        continue
    pe = pefile.PE(str(kimg), fast_load=True)
    inner = next((s for s in pe.sections if s.Name.rstrip(b"\0") == b".linux"), None)
    if inner is None:
        continue
    # Misc_VirtualSize is the payload; SizeOfRawData is padded to the file
    # alignment.
    data = inner.get_data()[: inner.Misc_VirtualSize]
    pe.close()
    if not data.startswith(b"MZ"):
        raise SystemExit(f"{kimg}: .linux is not a PE kernel image")
    kimg.unlink()
    kimg.write_bytes(data)
```

x86_64 kernels have no `.linux` section and pass through untouched. On aarch64 the build now logs `Unwrapped usr/lib/modules/7.0.0-34-generic/vmlinuz: 17478144 bytes from .linux`, and the image booted to healthy bun in 7.9 s under HVF. We lose stubble's devicetree matching, which only devicetree-only arm64 laptops need.

The fix started life as a *finalize* script, the hook mkosi runs at the end. That worked for the disk image. Then the aarch64 installer failed with `Error 0x7f048281`, because for `Format=uki` mkosi sets the kernel aside *before* finalize scripts run. As a *postinst* script, which runs right after package installation, it catches both. Two lessons, then: the aarch64 boot test in CI exists because x86_64 alone let this through, and "when does this hook run?" deserves the same care as "what does this hook do?".

### A read-only file on FAT

The first OS update in the lab rebooted into 2026.40.23 and worked. Then nothing got blessed, ever.

sysupdate's transfer said `Mode=0444`, a sensible-looking choice for a file nothing should modify. On the ESP, which is FAT, that becomes the FAT read-only attribute. But boot counting *is* modifying the file: systemd-boot counts down by renaming it. It couldn't, so it never set `LoaderBootCountPath`. With no count, there was nothing for `systemd-bless-boot` to bless, and a broken version would never have run out of tries. The fix is `Mode=0644`, and the next boot ran `+2-1` and was blessed as it should be. This is the kind of failure a test that only checks "did the new version boot?" never sees. The spike checked for the blessing, which is why it caught it.

### "Already started"

On x86_64, the installer UKI died on start with `Error registering initrd: Already started`. iPXE, it turns out, fetches `autoexec.ipxe` from the TFTP server it came from, even with a script built in, and our TFTP directory had one. iPXE didn't run it, but held on to it, and iPXE passes every image it still holds to the next EFI binary as an initrd. The UKI's own systemd-stub then tried to register its initrd and found one already there. `embed.ipxe` now frees that file on its first line, and both scripts chain with `--autofree`, so a failed attempt can't leave an image behind for the next one either.

### The ProxyDHCP race

iPXE's `dhcp` command waits for proxy offers only when the router's offer says `PXEClient`. A home router's never does. So whichever answer arrived first won, and sometimes that was the router's plain offer with no boot server in it. The embedded script now asks up to three times before it settles for `next-server`. That's a mitigation, not a fix.

### macOS, multicast, and a hub that forgets

The research plan's no-root fallback was QEMU's `-netdev dgram`, joining VMs over UDP multicast. On macOS every send failed with `EADDRNOTAVAIL`. Hence the hub inside the server VM. Then the hub had its own quirk: its stream server doesn't deliver frames to a second client on a reused socket. The symptom was a node whose `DHCPDISCOVER` got an offer that never arrived, and ARP that failed. So every QEMU start takes a fresh slot from a counter, 40 per server start, and when they run out you restart the server. Not elegant, but reliable.

### Fifteen bytes of service name

The claimed-pair test in CI failed every run it reached. Both VMs booted, both printed their claim keys, and `relish machines` never listed either. We first suspected the usual multicast suspects: the runner's route for 224.0.0.251, bridge snooping, a firewall. The cause was in our own constant. RFC 6763 caps a DNS-SD service name at 15 bytes, and we'd called ours `_reliaburger-unclaimed`, which is 21. mdns-sd checks that limit inside its daemon thread, after `register` has already returned `Ok`, so the machine announced nothing and said nothing about it. It's now `_rb-unclaimed._tcp`. Two tests guard it: one checks the length against mdns-sd's own limit, and one announces a machine and finds it with `relish machines`' browse, over this host's real interfaces. The second would have caught it on day one. A unit test of the parts proves little when the bug lives in the handshake between them.

The netboot demo found the next one, the day after. Three machines netbooted, installed and announced themselves, and `relish machines` listed all three, each with an address beginning `fe80::`. Claiming them by MAC then failed. Those are IPv6 link-local addresses, which every interface has from the moment it comes up. They're only reachable through a named interface (`fe80::1%eth0`), and mDNS doesn't say which one. The machines had IPv4 addresses too, from the router, a few seconds later. But the announcement had registered with mdns-sd's `enable_addr_auto()` before DHCP finished, and the IPv4 address never made it into what `relish machines` heard. The claimed-pair test missed it, because it checked only that the MACs were listed, then claimed by IP.

Three changes fix it. The machine waits, up to a minute, for an IPv4 address on its default-route interface (`appliance::address::detect`, the same function bun uses for its own address), and puts it in the announcement from the first packet. The claim API doesn't wait for this: it serves at once, and the announcement runs in a task of its own. Waiting for the address only delays the announcement. relish now merges the addresses from every answer a machine sends, instead of keeping the first, and `reachable_address` never picks a link-local IPv6 address to connect to. A machine that announces nothing else gets an error that says to give its IPv4 address. And claimed-pair now claims its first machine by MAC, and insists each listed MAC shows its IPv4 address.

### The Wyse's first night

On 15 November 2026 the first Wyse 3040 met `relish netboot`, with the Mac as the lab's router. The firmware took dnsmasq's address, followed option 60 to UDP 4011, and relish logged its answer. Then nothing happened: no TFTP request, and 1.2 seconds later the firmware was trying IPv6. A packet capture showed it hadn't retried the request, so the answer had arrived, and the firmware had chosen not to boot from it. The same exchange passed in CI every day under OVMF.

The difference was option 43. Our reply carried PXE's discovery control set to 8, meaning "the file named here is the one to boot; no menu, no boot servers". EDK2, the code most UEFI firmware's network boot is built on, reads any reply with option 43 as a PXE 1.0 offer and sends it through the boot menu logic. Since May 2013, EDK2 skips that logic when bit 3 is set and a file is named, which is why OVMF booted. Before that change, a reply with no menu fell back to the default item, "local boot", and that path gives up without fetching anything ([the old `PxeBcBoot.c`](https://github.com/tianocore/edk2/blob/4db921cee0961c9938b4eae68cd77e45f11addfc/NetworkPkg/UefiPxeBcDxe/PxeBcBoot.c#L866-L879)). Dell's firmware behaved exactly like the older code. pixiecore had met this already: its source says some UEFI firmware "will ignore ProxyDHCP responses that try to bypass boot server discovery control", and it sends option 43 only to BIOS and iPXE ([pixiecore's `dhcp.go`](https://github.com/danderson/netboot/blob/f5d248c4db462e626fd91ea2d383a09fe42102c0/pixiecore/dhcp.go#L213-L232)). Sidero's ProxyDHCP never sends it ([`proxy.go`](https://github.com/siderolabs/omni-infra-provider-bare-metal/blob/47026ceade31db9cfc4c6d87941e732df0d8550d/pkg/dhcp/proxy.go#L277-L359)).

So now only iPXE gets it (#1970):

```rust
if *file == BootFile::Script {
    options.insert(DhcpOption::VendorExtensions(pxe_vendor_options(
        request, port,
    )));
}
```

`file` is a `&BootFile`, a reference, and `*file` reads the value it points to. Comparing with `==` works because `BootFile` derives `PartialEq`; the compiler writes the comparison for us. In C you'd compare a tag field, and in Go two structs of comparable fields compare with `==` out of the box. Rust makes you ask for it, so a type without `PartialEq` can't be compared by accident.

While we were there, the reply also gained `sname`, the boot server's name field, set to its address, as pixiecore and Tinkerbell's smee send it. EDK2 ignores it, but other firmware may read it.

The lab didn't have to wait for the fix. Letting dnsmasq name the boot file itself, with no option 60, takes relish's DHCP answer out of the picture, and the Wyse loaded iPXE, `boot.ipxe` and the installer at once. The Mac's README keeps that recipe for the next firmware that surprises us.

### A driver that needs a driver

The installer then booted to a login prompt and sat there. Its screen said `systemd-networkd-wait-online` had failed, and then `reliaburger-install: FAILED: can't fetch …`. The capture showed not one packet from it: it had never asked for an address.

The Wyse's RTL8111 needs two modules. `r8169` drives the controller, and `realtek` drives its PHY, the chip that negotiates the link on the cable. `r8169` doesn't call into `realtek`; it declares `softdep r8169 pre: realtek`, "load that one first", and `modprobe` honours it. mkosi copies hard dependencies only, so the installer had `r8169` and an empty `drivers/net/phy/realtek/` directory. Without its PHY driver, `r8169` never brings the link up. CI's VMs use virtio, which has no PHY, so nothing there could have noticed.

Looking for siblings found a bigger gap: no Intel or Broadcom drivers at all, so the installer would have failed the same way on most mini PCs. The fix lists them, and `installer_modules.py` makes the class of bug visible. It reads the UKI's `.initrd` section, unpacks the cpio archive the kernel would, and fails on any carried module whose soft dependency is missing, on any driver from a fixed list that isn't there, and on missing firmware for those drivers. Run against the Wyse's installer from that night, it names exactly `realtek`, `e1000`, `e1000e`, `igb`, `igc` and `tg3`. QEMU can't emulate the RTL8111, so reading the artefact is the only CI check that sees this bug.

### A screen that waited for the claim

Claiming asks you to compare each machine's claim key with its monitor. In the three-Wyse run (#407), none of the monitors showed one. Each sat on the boot's last kernel messages, a probe error from an audio driver at about 40 seconds, while `relish machines` listed all three keys.

The console's unit said `After=reliaburger-seed.service`, which reads as harmless: show the status once the seed is sorted out. But on an unclaimed machine the seed unit never finishes starting. It's a `Type=oneshot` with `TimeoutStartSec=infinity`, and `bun appliance prepare` sits in it serving port 9119 until a seed arrives. So systemd held the console back until the claim, the one moment the claim key stops mattering. The console's own test rendered the screen with a key on it and passed. Nothing had ever started the unit on a machine waiting to be claimed.

The seed unit's own line, `no seed: unclaimed, claim key … on port 9119`, didn't help either. It goes to `/dev/console`, and that's the last `console=` on the command line, the serial port the 3040 doesn't have. The installer had already met this (see "Booting from a wire" above) and writes to `/dev/tty1` itself.

The fix is to order the console after nothing of ours. It redrew every five seconds (the dashboard that replaced it polls on the same beat) and already said "waiting for DHCP" or "not answering" on its own, so starting early costs nothing. We didn't also copy the seed's line to tty1: the console cleared tty1 on every redraw, so the line would have lasted five seconds at most.

Starting early did expose something. The console, prepare and bun all start through the same launcher, `/usr/lib/reliaburger/start`, which copies the image's bun into `/var/lib/reliaburger/bin` when it's newer. With the console beside prepare, two launchers could now write the same temporary file at once on a first boot. (The console and bun already started together on a claimed node after an OS update, so the race wasn't entirely new.) So the launcher takes a lock first:

```sh
exec 9>"$bin/.install.lock"
flock 9
# ... read the versions, install if newer ...
exec 9>&-
```

`exec 9>file` opens the file as descriptor 9 for the rest of the script, and `flock 9` waits for an exclusive lock on it. The `exec 9>&-` before starting bun matters as much as the lock. An `exec` keeps the process's open descriptors, so without it bun would hold the lock for as long as it ran, and the console's next restart would wait for ever. `test_start.py` checks both: a launcher waits while the test holds the lock, and a bun it started can take the lock itself.

`test_console_unit.py` now refuses a console ordered after any of our units that can wait for ever, and the claimed-pair test in CI reads each unclaimed VM's screen before claiming it. It doesn't photograph the screen: `/dev/vcs1` holds the text on tty1, so the test reads it over the lab image's SSH and looks for the key that port 9119 serves.

### A tour that couldn't build

The tour's first step is `relish build burger/burger.toml`, and on the Wyse cluster it failed:

```
error: API error (status 503): {"error":"no builder available: buildah is not on this node's PATH and no peer reports the capability"}
```

That was no surprise to the image. `mkosi.conf` lists the quickstart guest's packages "less Buildah", and `test_guest_images.py` keeps it that way. It was a surprise to the docs, which sent appliance users through a tour whose first command can't work there, and to the error, which said what was missing without saying what to do.

We could have added Buildah. Its cost isn't only megabytes. Every package goes into both 1.1 GB `/usr` slots, a build pulls a toolchain image and writes layers to an eMMC we're counting writes on, and a multi-platform build on a 2 GB Atom is slow at best. A build also runs whatever `RUN` steps a Dockerfile holds, on the machines that keep the cluster's state. The appliance's whole pitch is that it does one job.

So for 0.3.2 the appliance stayed without it, and the refusal learnt to name the ways out. bun builds the message in one function, `no_builder_error`, rather than inline in the handler, so a test can hold it to its promises: it shows `docker push <node>:5050/<name>:<tag>`, points at `relish manual images`, and suggests adding a node with Buildah, since bun hands a build to any peer that reports it. A second test checks that the manual section it names exists, so a renamed heading can't leave the error pointing at nothing.

That was the interim fix. A tour whose first step needs a laptop with Docker isn't much of a tour, though, so in 0.3.3 we went back and priced Buildah properly, file by file rather than by reputation.

Ubuntu's `buildah` package says it installs 125 MB. Unpack it and the `buildah` binary is 31 MB. The other 97 MB is `/usr/libexec/buildah`: `imgtype`, `copy`, `tutorial` and five more, Buildah's test helpers, which Debian ships for its own package tests. `strings` on the binary finds no path into that directory, so Buildah never runs them, and one `RemoveFiles=` line drops them from the image. Then there are the dependencies. mkosi installs no Recommends, which is what keeps the image small, but it means we have to name what Buildah can't work without. `containers-common` depends on a virtual package, `container-network-stack`, and we name `netavark` so apt doesn't pick a provider for us; a `RUN` step that uses the network needs it. libgpgme depends on `gnupg | gpg`, and apt takes the first alternative, which is a metapackage that brings GnuPG's agent, key server client and S/MIME tool. Naming `gpg` satisfies the dependency with the bare tool. The rest of the recommends stay out: bun builds with the `vfs` driver (no `fuse-overlayfs`), runs `RUN` steps with the runc the node already has (no `crun`), and never preprocesses a Containerfile (no `cpp`).

The first CI build measured it: the x86-64 `/usr` went from 667 MB to 721 MB, so 54 MB in each 1,100 MB slot. The slot has room, and an OS update still writes only one of them.

The eMMC was the other worry, and it turned out better than feared. Buildah's storage lives in `<storage.data>/buildah`, on the data partition, which is Btrfs. The `vfs` driver makes each layer by copying the layer below it, which sounds like the worst possible thing to do to flash. But containers/storage copies with `FICLONE` first, and on Btrfs that's a reflink: the new layer gets new metadata and shares its parent's blocks. The layers that really get written are the ones pulled and the ones a build makes. The appliance profile already capped the build cache at 1 GiB, so base images stay between builds without filling the disk.

Two things the price doesn't change. A build still runs the Dockerfile's `RUN` steps on a machine that holds the cluster's state, as it does on any node, and manual 17 says so. And an appliance has no emulator, so a multi-platform build can only run `RUN` steps for its own architecture. The burger's Dockerfile cross-compiles (its Go stage runs on `$BUILDPLATFORM` and only `COPY`s into the arm64 image), so the tour doesn't notice.

`test_guest_images.py` used to hold the appliance to "the guest's packages less Buildah"; now it holds it to the guest's packages, full stop. A new check, `image/tests/builder_packages.py`, reads `mkosi.conf` in the unit tests and each built image's manifest in CI: Buildah, its configuration, `netavark`, `gpg` and runc have to be there, the test helpers gone, and GnuPG's agents, `fuse-overlayfs`, `crun` and `cpp` absent, so a dependency change upstream can't quietly bring them back. The manifest check proves the packages are there, not that they work. For that, CI's seeded-pair test, which already boots two appliances into a cluster, now runs the tour's `relish build burger/burger.toml` against them. The build has to push both platforms into Pickle. Its base images first came straight from ECR Public through the runner's NAT, until ECR Public started refusing the runner's shared address with `toomanyrequests` and failing a test that has nothing to do with ECR's quota ([#3281](https://github.com/reliaburger/reliaburger/issues/3281)). Now the runner fetches the two digest-pinned images once, with retries and Docker Hub as a second source, keeps them in the Actions cache, and serves them on the test's bridge with the same `mirror.py` the Linux suites use. A `registries.conf` drop-in on each node puts that mirror ahead of ECR Public. Buildah still checks every digest, so the mirror needs no trust, and if it isn't there the nodes pull from ECR Public as before. The refusal stays for a cluster where no node has Buildah, minus its claim that appliances never do.

### A runc that couldn't wait

We picked Ubuntu over Debian "mostly for runc", and in December 2026 runc was the package we stopped taking from Ubuntu.

A fast `runc exec` can lose its exit. runc 1.3.0 to 1.3.5 and 1.4.0 to 1.4.1 start listening for `SIGCHLD` on a background goroutine, and a command that exits before that goroutine gets going leaves runc waiting for a signal that has already come and gone ([runc#5208](https://github.com/opencontainers/runc/issues/5208)). Chapter 15 tells how bun works around it ([#2881](https://github.com/reliaburger/reliaburger/issues/2881)) and how `relish wtf` names an affected node. Upstream fixed it in 1.3.6 and 1.4.2. Ubuntu 26.04 still shipped 1.4.0, with no fixed package in sight. A workaround is fine for a Linux server someone else runs. On the appliance we own the OS, so an upstream fix shouldn't have to wait for a backport ([#2909](https://github.com/reliaburger/reliaburger/issues/2909)).

So the image builds runc itself. The pin is two lines in `mkosi.conf`:

```ini
Environment=
        RUNC_VERSION=1.4.4
        RUNC_SHA256=d2a81455be48938b80ba512a9b472826de111aa8a63d50329ff5596ea97dd0a7
```

Why 1.4.4 and not 1.4.2, the first fixed one? By December 1.4.2 was eight months old. 1.4.3 fixed a low-severity CVE, and 1.4.4 a high-severity one in `runc restore` (CVE-2026-119101), plus a workaround for a kernel bug from Linux 6.17 to 7.1 that corrupted runc's memory when it set cgroup v2 device rules. 26.04's kernel sits in that range. Staying on 1.4, the series Ubuntu ships, keeps the jump small; 1.5 and 1.6 are out, and they can wait for a release of their own.

The checksum is the SHA-256 of `runc.tar.xz`, the source tarball upstream attaches to each release. Three sources agree on it: GitHub's digest for the asset, the release's PGP-signed `runc.sha256sum`, and the file we downloaded. We could check the tag's signature instead, but then the build would have to fetch and trust the maintainers' keyring, and a key is a moving part. A pinned hash names the exact bytes. If upstream ever replaced the tarball, the build would stop, which is what we'd want.

mkosi has a place for this. Build scripts run in an *overlay* on top of the image: a layer that sees the image's files, takes the writes, and is thrown away afterwards, along with the `BuildPackages=` installed into it. So Go, `libseccomp-dev`, `gcc` and `make` are there while runc builds and never reach a `/usr` slot. Only what the script puts in `$DESTDIR` gets copied into the image. The build script runs without a network, by design; the network belongs to the prepare script, which mkosi runs twice, once with `final` and once with `build`, in that same overlay. Ours only has work to do on the second run:

```bash
[ "${1:-}" = build ] || exit 0
…
curl -fsSL --retry 3 -o "$tarball" \
    "https://github.com/opencontainers/runc/releases/download/v$RUNC_VERSION/runc.tar.xz"
if ! echo "$RUNC_SHA256  $tarball" | sha256sum --check --status; then
    echo "runc $RUNC_VERSION: runc.tar.xz doesn't match RUNC_SHA256 in mkosi.conf" >&2
    exit 1
fi
```

The `.chroot` suffix on `mkosi.prepare.chroot` and `mkosi.build.chroot` has mkosi run them inside the image, so they compile with 26.04's own Go and headers rather than the CI runner's. The release tarball vendors its Go modules, so the build sets `GOFLAGS=-mod=vendor` and `GOTOOLCHAIN=local` and never asks the network for anything. It has no git history either, which runc's Makefile uses to name the commit, so we pass `COMMIT=v$RUNC_VERSION`.

Static or dynamic? Upstream's release binaries link libseccomp statically, a pinned 2.6.0 built from source. We link against the image's `libseccomp2` instead, as Ubuntu's own package does. Ubuntu patches libseccomp, and the weekly OS build picks those patches up without us touching the pin. A static binary would freeze libseccomp until our next runc bump, and the LGPL would have us ship libseccomp's source beside it, as upstream does. apt doesn't know our runc exists, so nothing would hold `libseccomp2` in the image if every package that pulls it in went away. `Packages=` names it.

The runc lands at `/usr/bin/runc`, where 26.04's package put it. bun finds runc on its `PATH`, and so does Buildah for `RUN` steps, so neither changed. The package itself has to go, though, and stay gone: it ships a second runc at `/usr/sbin/runc`, which comes before `/usr/bin` on systemd's default `PATH`, so a dependency that dragged it back could quietly put Ubuntu's runc in front of ours. Nothing depends on it today (Buildah only recommends `crun`), which is why the check has to be explicit.

Four checks hold it together, from cheapest to most real:

- `image/tests/runc_pin.py config` reads `mkosi.conf`, as the unit tests do: a well-formed pin, no config (lab profile included) naming the `runc` package, `libseccomp2` named, every build package there, both scripts executable. Its tests also run the two scripts with a fake `curl` and a fake `make`, so a tarball that doesn't match the pin fails before anything unpacks, and a build that reports another version installs nothing. That last guard lives in `mkosi.build.chroot` itself: it runs the fresh binary's `--version` and refuses one whose first line isn't `runc version 1.4.4`.
- In CI, `runc_pin.py manifest` reads each built image's package list: no `runc`, and `libseccomp2` present.
- The seeded pair, which already boots two appliances into a cluster, asks node 1 for `runc --version` over the lab's SSH and checks it against the pin. That's the runc bun will find.
- A Rust test reads the pin out of `mkosi.conf` with `include_str!` and runs it through `RuncVersion::parse`, the parser behind bun's log line and `relish wtf`. It checks that the version parses as the pin and that it isn't one that loses exec exits, so a bump into the affected range would fail in `cargo test`. That's also what `relish wtf` shows for an appliance: its runc check gives a row only for an affected runc, so a node on 1.4.4 gets none. The version itself is in bun's `/v1/version` answer and on the console's Versions tab.

`test_guest_images.py` changed too. It used to hold the appliance's package list to the quickstart guest's, runc included; now it's the guest's list less runc, and runc must not be in the appliance's. `builder_packages.py` stopped naming runc among Buildah's needs, since a package check can't see a runc that isn't a package.

The last piece is noticing a new release. The quiet-week check, which skips publishing when nothing changed, compares the package manifest and the git tree of `image/`, so a bump changes the tree and publishes. A new upstream release changes nothing on our side, though, so somebody has to look. `runc_pin.py newer` takes upstream's release tags (`gh release list -R opencontainers/runc`), fails when a newer patch of the pinned series is out and names any newer series. It's a step in the dependency refresh that opens every minor release in `docs/releasing.md`, and a bump is one PR: the version and its hash.

What we left alone: Go. The build uses Ubuntu's `golang-go`, and a Go security update changes our runc without changing the manifest or the tree, so the quiet-week check won't publish for it alone. Any other change in that week's build ships it. We also left Linux servers as they were. `relish setup --ssh` and `docs/linux-servers.md` still install the distribution's runc and rely on `relish wtf`'s note. Whether they should get our build instead is a question about who owns a machine we didn't install, and it's still open.

### Reading it all again

Before the 0.3.0 gate, four reviewers read the train against `main`, and the netboot server gave up a handful of small bugs that no test had tried.

The TFTP sender waited for each acknowledgement with `tokio::time::timeout(negotiated.timeout, socket.recv(...))`, inside the loop. That reads as "wait up to two seconds for a packet", and it is, every time round. But a packet that isn't the one we want, an old ACK repeated by a client whose clock is out of step with ours, ends the wait and starts a fresh one, so a lost DATA block could wait for ever while stale ACKs kept arriving. The fix is to wait for a *moment*, not a *duration*: `resend_at` is set when a packet goes out, and the loop waits with `tokio::time::timeout_at(resend_at, ...)`. Stray packets come and go, and the deadline stays put. The test sends a stale ACK every 100 ms and expects the lost block again within about one timeout; against the old loop it failed, as it should.

The rest were one-liners with tests. A requested TFTP timeout over 30 s is declined (RFC 2349 lets a server accept the client's value or leave it out, never answer another), and at most 64 transfers run at once, after which a request is told the server is busy. A "y" typed for one machine's wipe question could land just after the next one appeared, so for a second after a question is shown, an answer is ignored and the operator asked again. `relish netboot` exited 0 when one of its four servers died, because the `select!` arm just returned a message; it now returns an error, so a script notices. And 32-bit x86 UEFI firmware, option 93 value 6, was being sent our 64-bit iPXE, which it can't run; it's now refused with a reason, like BIOS.

### What time is it here?

The three-Wyse lab measures intervals: from the moment `relish netboot` starts serving, how long until each machine says `ack on 4011`, finishes its download, reports `installed`. The log printed none of those times, so someone sat beside it writing them down. Now every line starts with the local time, `21:04:17 dhcp: …`. All of them pass through the one `Log` closure, so the fix is a pure function, `stamped(time, line)`, that a unit test can call with a fixed time, plus one call to read the clock.

Reading the clock turned out to be the interesting part. The `time` crate was already a dependency, but it won't tell you the local offset from UTC in a process that has more than one thread. Working that out on Unix means calling C's `localtime_r`, which reads the `TZ` environment variable, and another thread changing the environment at the same moment is undefined behaviour. A library can't rule that out, so `time` refuses, and under tokio's multi-threaded runtime it would refuse every time. `jiff`, which `k8s-openapi` already pulled into our build, reads the time zone file itself and never touches the C library's state, so `jiff::Zoned::now().time()` is safe from any thread. It costs a direct dependency on a crate we were already compiling, with three of its features switched on.

### A binary that can't write next to itself

We covered bun's version above. The lesson is broader: anything that assumes it can write next to its own executable breaks on an immutable OS, and it breaks late, at upgrade time, long after the first boot looked fine.

### Reading Sidero's Omni

We read Sidero Labs' Omni bare-metal provider (`siderolabs/omni-infra-provider-bare-metal`) for ideas only, and copied no code. It encodes few vendor quirks. Its main defence against boot loops is server-side state plus one-shot PXE through a BMC, which a Wyse doesn't have. Four ideas did transfer. The installer puts the disk first in the boot order, and sends machines that are already installed back to their disk. `embed.ipxe` gives up after about 30 s. CI builds iPXE's `snp.efi`, which drives the NIC through the firmware's own driver, and makes it the default. And `boot.ipxe` works out its own server, for firmware that has iPXE built in and skips our embedded script. The rest went into notes for `relish netboot`.

We went back after the Wyse's first night, this time reading for firmware quirks, and the most useful finding was what Sidero leaves *out*: option 43, on every reply. Its commit history shows the same lesson from the other side. Without option 43, EDK2 takes the reply as a "BINL" proxy offer and asks again on 4011, so their server answers there too. Sidero runs Raspberry Pi 4s by serving the community UEFI firmware over the Pi's own network boot, but only in a guide, with no code; Tinkerbell's smee answers the Pi's bootloader by MAC prefix. Neither covers the Pi 5. That shaped the Pi plan below.

## What's next

The spike's interim record was a pass for everything that could be proven without hardware. Turning it into part of Reliaburger was the [product plan](../plans/archive/2026-10-01-plan-appliance-product.md) for 0.3.0, and its last step was the hardware.

- **The exit test, on three Dell Wyse 3040s.** The lab had ten, but on 7 October 2026 we decided the gate needs only three, and on 23 November that three are enough for the exit test as a whole. The go/no-go was 3 of 3 claimed, a working cluster within an hour of power-on, 1.0 GB free per node under the workload, five years of eMMC life, and a fallback within ten minutes. It ran twice with only the real commands, `relish netboot` on a MacBook over a USB-C Ethernet adapter with the Mac as the lab's router, and `relish machines claim` for the cluster: on 0.3.0's lab build (20 and 21 November) and again on the released 0.3.2 (23 November). All three machines were claimed both times. The cluster was working 38 minutes after the first power-on the first time and about 25 minutes the second, the lowest `MemAvailable` was 1.38 GB, and a `relish os upgrade` across the three nodes finished with quorum throughout. We had worried whether Linux 7.0 would hang on reboot without our `dw_dmac` blacklist, since a node that can't reboot can't finish an A/B update. With it, warm reboots worked, apart from one installer reboot that hung once and never again (#2163). Two criteria missed. The eMMC writes work out at 2.2 years on the leader, accepted for now and cut in a later release (#2201). The fallback took 10 min 28 s and then 11 min 38 s, which is what ["The second Wyse run"](#the-second-wyse-run) was about. The [Wyse lab record](../qualification/2026-11-20-wyse-3040.md) has every number and the go/no-go.
- **The fallback on the hardware, again.** Two tries of 150 s, measured from the kernel's start, should bring the 3040 down to about 8 min 31 s, and a node whose network never comes up, or whose boot check hangs, should now fall back rather than sit there. Both are models and QEMU tests until the Wyses run them (#2143, #2245). The same lab run checks node pressure after a cold boot (#2242), the boot logs on every try (#2149), and the console dashboard (#2150) on real screens.
- **Raspberry Pis, later (#1971).** Many people will try the appliance on a Pi, and today it can't run there. A Pi boots through its own firmware, not UEFI, and Ubuntu's generic arm64 kernel lacks the Pi's SD and PCIe controllers. Ubuntu runs Pis on a separate kernel, `linux-raspi`. So the Pi 4 and Pi 5 need a second boot platform: an image on that kernel, the Pi's own network boot in `relish netboot`, and A/B updates through the Pi firmware's `tryboot` instead of systemd-boot. A dated plan comes first.
- **Smaller things with known answers:** a way for the installer to find its server under Secure Boot, which drops the command line iPXE passes.

The shape is clear, though. The operating system is now one more artefact that Reliaburger builds, signs, rolls out and rolls back, like bun. It just happens to be the one bun stands on.
