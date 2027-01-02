# Appliance: netboot, claim and `relish os`

**Component:** the appliance OS, `relish netboot`, `relish machines claim`, `relish os`
**Status:** Shipped in 0.3.0 (#401–#406); the Wyse exit test (#407) runs alongside the release
**Reconciled against:** not reconciled
**Sketches:** §5 (what's deferred)

---

## 1. Overview

0.3.0 turns a bare x86_64 or arm64 machine into a node with no distro install
and no login. Three pieces do it, and this document covers each one's
protocol, state and security model:

- **`relish netboot`** answers a machine's network boot, hands it a signed
  installer, and writes the appliance image to its disk. Wiping a disk that
  isn't blank needs an operator's yes (§2).
- **Claiming** joins an installed machine to a cluster over the LAN. The
  machine shows a claim key on its console, and `relish machines claim` sends
  it a seed over TLS pinned to that key (§3). The other way in is a seed
  carried on an `RBSEED` USB stick (§3.6).
- **`relish os`** updates the appliance OS across the cluster, one node at a
  time, onto the inactive half of an A/B `/usr`. If a node doesn't come back
  healthy, systemd-boot falls back to the old image (§4).

Users read [manual chapter 17](../manual/17_appliance.md) and the book's
[Becoming the OS](../book/15a-becoming-the-os.md). The CI lab that runs all
of this against QEMU is `image/lab/` and `.github/workflows/appliance.yml`.

### 1.1 The image

The image is built with mkosi from Ubuntu 26.04 (`image/mkosi.conf`):
systemd-boot, an unsigned unified kernel image (UKI), and the partitions in
`image/mkosi.repart/`:

| Partition | Format | Size | Notes |
|---|---|---|---|
| ESP | vfat | 512M | systemd-boot and the UKIs |
| `/usr` slot A | EROFS, dm-verity data | 1100M | label `reliaburger_<version>`; its root hash is the UKI's `usrhash=` |
| `/usr` verity A | verity hash | 64M | |
| `reliaburger-data` | btrfs | grows to fill the disk | `/etc`, `/var`, `/var/lib/reliaburger` |

On first boot `systemd-repart` grows the data partition and adds an empty
`/usr` slot B and its verity partition (`/usr/lib/repart.d/50-usr-b.conf`,
`51-usr-verity-b.conf`). `/usr` is read-only and verified block by block, so
everything a node changes lives on the data partition. That's also why an OS
update never touches the cluster's state (§4.4).

The image has Buildah, so every appliance node can run `relish build`
(#2144). Its storage is `<storage.data>/buildah` on the data partition, where
the `vfs` driver's layer copies are Btrfs reflinks, so a layer costs metadata
rather than a second copy of its parent's blocks on the eMMC. The appliance
profile keeps a 1 GiB build cache (`src/appliance/seed.rs`). mkosi installs no
Recommends, so `mkosi.conf` names the two Buildah needs: `netavark`, the
network stack for `RUN` steps, and `gpg`, which satisfies libgpgme's
`gnupg | gpg` without GnuPG's agents. `RUN` steps use the image's runc. The
package's test helpers in `/usr/libexec/buildah` (97 MB of the package's
125 MB) are removed. Buildah adds 54 MB to each `/usr` slot: on x86-64 the
EROFS image went from 667 MB to 721 MB of the slot's 1,100 MB. `image/tests/builder_packages.py` checks the
config and each built manifest, and CI's seeded pair builds the tour's burger
on two appliances. With no node able to build, bun still refuses with
`no_builder_error` (`src/bun/build_runner.rs`), which names the ways out.

The image's runc isn't Ubuntu's package (#2909). `mkosi.conf` pins an
upstream release, `RUNC_VERSION` and the SHA-256 of its `runc.tar.xz`, in
`Environment=`. `mkosi.prepare.chroot` fetches the tarball in the build
overlay and checks it, and `mkosi.build.chroot` builds it there, offline,
with the image's `golang-go` against its `libseccomp2`, and installs
`/usr/bin/runc`. The build overlay and its `BuildPackages=` never reach the
image. `image/tests/runc_pin.py` checks the config in the unit tests, each
built manifest (no `runc` package, `libseccomp2` present) in CI, and a
booted node's `runc --version` in the seeded pair; its `newer` command is a
step of every dependency refresh (`docs/releasing.md`). Linux servers keep
their distribution's runc.

Lab builds add `openssh-server` for debugging. Published images don't have
it, and `image/tests/no_ssh_server.py` checks it twice. Its unit test reads
the mkosi configs, where only a `Profiles=lab` drop-in may name an SSH
server. In CI it reads each built image's manifest, where a published build
must list none and a lab build must list `openssh-server`.

systemd-networkd brings the wired NIC up with DHCP, in the image and in the
installer, from `/usr/lib/systemd/network/80-wired.network`. Static
addressing comes later, from the seed or the claim. That file matches
`Type=ether` and `Kind=!veth`: a veth is an Ethernet link too, and without
the second line networkd configured every container's host-side `veth-*` and
ran DHCP on the `vtc-*` peer until Bun moved it into the container, hundreds
of journal lines a minute and a second manager on links Bun addresses and
routes itself (#2620). A physical NIC has no kind, so it still matches.
Bridges and WireGuard links aren't `Type=ether`, so no file matches them.
`image/tests/test_networkd.py` holds every `.network` file in `image/` to
this; on a booted node, `networkctl list` shows the veths `unmanaged`.

`reliaburger-link-check` (#2583) logs, on every boot, when a wired NIC got
its link: `reliaburger-link-check: link up on enp1s0 (r8169), 34 s after
the kernel started`. A wired NIC is one with a device behind it, of type
Ethernet and not wireless, so bridges, veths and Wi-Fi don't count. If none
has a link 60 s after systemd-networkd started, it logs what the kernel
sees of each (driver, PCI address, operstate, carrier, speed, PCI power
state, PHY driver, `ip -d -s link`, the driver's and `AER:` kernel lines),
then tries two things and says which one brought the link back: `ip link
set down` and `up` on each (15 s), which restarts autonegotiation as a
replug does, then an unbind and bind of each NIC's driver (30 s), which
resets the chip and its PHY as a cold boot's probe does. If neither works it
logs the state again and says a power cycle is the remedy. It runs only
when no wired NIC has a link, so a machine with one cable in two ports is
left alone, and a node it acts on is offline anyway. It's done under 110 s
after networkd started, so on a node whose networkd starts in the first
minute it ends inside the boot deadline's 180 s, and a counted boot whose
link a rebind brought back can still pass its check. It's `Type=exec`, holds nothing up and never fails the boot. It
exists because wyse-1 came back from a warm reboot on 23 November with no
link (#2245): a replug didn't fix it, a power cycle did, and nothing
recorded the NIC's state. In QEMU (an e1000e with its link set off through
the monitor) the rebind works on the Ubuntu 26.04 kernel: the interface
comes back under the same name and networkd configures it again.

With no login, the local keyboard reaches only tty1's status screen
(`reliaburger-console.service`, #2279). A logind drop-in sets `NAutoVTs=0`
and `ReserveVT=0`, so tty2 to tty6 get no getty, and Ubuntu's
`getty-static.service`, which starts them when logind is missing, is masked.
`ctrl-alt-del.target` is masked, and the image's preset disables
`reboot.target`: the target is its alias, and systemd's 90-systemd.preset
enabling it made `preset-all` replace the mask with the alias in the first CI
build. `CtrlAltDelBurstAction=none` stops PID 1 forcing a reboot on seven
quick presses. `kernel.sysrq = 176` keeps only
SysRq's sync (16), read-only remount (32) and reboot (128): the gentlest way
to restart a hung node with no login, and nothing the power button doesn't
already give someone at the keyboard. Killing processes (64) and dumping
tasks or memory (8) stay off. Physical access is still root. The drop-ins and
the sysctl live in `/usr`, so an update brings them; the masks are in `/etc`,
where etc-sync adds them on existing nodes. `image/tests/local_keyboard.py`
checks the config in its unit test and each built image's `/usr` partition
(with its factory `/etc`) in CI, settling every value as systemd would. It
also holds the two things the hardening mustn't take away: the console unit
is present, unmasked and still owns tty1 (`StandardInput=tty`,
`TTYPath=/dev/tty1`), and the SysRq mask keeps all three of S, U and B. A
value of 0 fails as surely as one that adds signalling, because it leaves a
hung node with no login nothing but the plug. In the image's own config
(`local_keyboard.py config`) the mask in `/etc` is required; only a built
image may instead have no `ctrl-alt-del.target` at all.

`kernel.sysrq` gates the keyboard and a serial break only. Root writing
`/proc/sysrq-trigger` can use every function whatever the mask says, so the
boot check's `echo b` fallback (section 4.4) and the Wyse lab's hard
resets over SSH (`echo b > /proc/sysrq-trigger`) are untouched. The serial
console keeps the getty `systemd-getty-generator` starts for the last
`console=` argument; root is locked, so it gives no shell. The SysRq setting
is the only line in `60-reliaburger-sysrq.conf`; other sysctls the appliance
sets, such as `vm.compact_unevictable_allowed` (#3012), get files of their
own.

## 2. `relish netboot`

### 2.1 What it serves

`relish netboot` is three small servers inside relish (`src/relish/netboot/`).
Nothing is installed on the serving machine:

- **ProxyDHCP** on UDP 67 and 4011 (`dhcp.rs`). It never hands out an
  address: `yiaddr` is always `0.0.0.0`, so the router stays the DHCP server
  and netboot only adds boot options. It answers only clients whose vendor
  class starts with `PXEClient` or `HTTPClient`. A Discover on 67 gets an
  Offer, a Request on 67 gets an Ack only if option 54 names this server, and
  a Request on 4011 always gets an Ack. With `--mode-dhcp-proxy` it listens on
  4011 only and leaves 67 to a local dnsmasq. That's the Mac-as-router lab
  setup.
- **TFTP**, read-only, on UDP 69 (`tftp.rs`). It supports blksize (up to 1468),
  tsize and timeout, and serves the iPXE builds and a one-line `boot.ipxe`.
- **HTTP** on `--http-port` (default 8080, `http.rs`). Routes are
  `/boot.ipxe`, `/{arch}/{file}`, `POST /disk` and `GET /disk/{ticket}`.

UDP 67, 69 and 4011 need root or `CAP_NET_BIND_SERVICE`. The server runs for
`--for` (default an hour) or until Ctrl-C.

### 2.2 What it serves only after checking

At start, `artefacts.rs` takes the newest version in each architecture
directory and checks it before serving anything. It verifies the Ed25519
signature on `reliaburger-os_<version>.SHA256SUMS` against the release keys
compiled into relish, then checks the SHA-256 of every file the sums list
names. The installer, the `.raw.zst` disk image and the SNP iPXE build are
required. iPXE and the installer UKI are held in memory and sent from the
bytes that were hashed: the installer is what checks the disk image's
signature. Other files are served from disk, and one that changed since the
check gets a 409, not stale bytes. `--key` adds a trusted public key, with a
warning. A CI lab build uses it for its throwaway run key.

### 2.3 The boot chain

1. PXE firmware gets `ipxe-<arch>.efi` over TFTP. A UEFI HTTP Boot client
   (architecture 16 or 19, or class `HTTPClient`) gets
   `http://<server>/<arch>/ipxe-snp-<arch>.efi` instead.
2. iPXE (user class `iPXE`) gets `boot.ipxe`. The embedded script prefers the
   ProxyDHCP next-server, retries DHCP three times, and gives up after about
   30 seconds with `exit 1`, so the firmware moves on to the disk.
3. `boot.ipxe` over TFTP chains to the HTTP one, carrying the machine's MAC,
   SMBIOS UUID and architecture.
4. The HTTP `boot.ipxe` answers with either the install script or a script
   that sets `reliaburger-next` and exits 1 (§2.4). An iPXE `exit` ends only
   the script it's in, so the embedded script checks that setting after its
   chain fails, and exits to the firmware at once instead of retrying as if
   no server had answered (#2603). The install script chains the installer UKI with
   `reliaburger.url=`, `reliaburger.ask=http://<server>/disk?mac=…&uuid=…&ticket=…`
   and `reliaburger.done=http://<server>/installed?mac=…&uuid=…&ticket=…`
   (only when the machine sent a MAC or UUID), `reliaburger.reinstall=1` for
   `--reinstall`, and serial and VGA consoles. The ticket is a random install
   ticket issued with the script; the installer's reports carry it back.

UEFI only. A BIOS client is ignored and logged. Secure Boot must be off: iPXE
passes the kernel command line, and with Secure Boot on a UKI ignores it.

### 2.4 Which machines it answers

- `--mac` (repeatable) limits everything, DHCP, `boot.ipxe` and `POST /disk`,
  to the listed machines.
- Each machine it installed goes into `netboot-installed.json` in the served
  directory, written atomically, `{machines: [{mac, uuid, arch,
  installed_at}]}`. A machine is recorded when its installer reports success
  (`POST /installed`) with the install ticket issued to it, after the image
  is written, its hash checked and its boot entry made. Fetching the
  installer records nothing, so a machine whose install failed gets the
  install script again. A disk report (`POST /disk`) needs the ticket too,
  once per ticket. At most 256 tickets are outstanding, each for an hour,
  and a machine holds one: a new ticket cancels its older one.
- A ticket goes only to the address the machine's latest DHCP request (to
  UDP 67 or 4011, from an address of its own) came from, or asked the LAN's
  DHCP server for (option 50 in a broadcast DHCPREQUEST, ciaddr still
  0.0.0.0). iPXE takes its boot file from relish's proxy offer and its
  address from the LAN's server, and that address needn't be the one the
  firmware asked from on 4011: in CI's reinstall the firmware asked from
  `.111` and iPXE fetched `boot.ipxe` from `.110`. A `boot.ipxe` from
  anywhere else gets the install script without a ticket, and relish logs
  that it withheld one. So a host that only speaks HTTP can't mark another
  machine installed, ask a question about its disk, or fill the ticket table.
  This isn't authentication: DHCP isn't authenticated either, so a host that
  forges a DHCP request with another machine's MAC, or spoofs its address
  (which needs ARP spoofing to win the TCP handshake), can still get that
  machine's ticket. The install LAN is trusted for availability; image
  integrity doesn't depend on it, since the installer checks signed sums.
- `--for` doesn't cut an install off: when it's up, relish waits up to 20
  more minutes for installs that were sent the install script and haven't
  reported.
- A recorded machine gets `exit 1`, with `reliaburger-next` set, and boots
  its disk on relish's first answer. With `--reinstall` it
  gets the installer once per run, and the run writes `reinstalled_at` into
  the record: a later `--reinstall` run gives `exit` to a machine whose
  `reinstalled_at` is under 24 hours old, unless `--reinstall-again` is
  passed (#2885).
- A machine whose wipe was declined this run gets a script that boots its
  disk.
- With `--stream-logs` (and in `relish machines logs`), boot log lines from
  a machine relish answered go to `logs/<mac>.log`; lines from any other
  address, which anyone can forge, share `logs/unserved.log`, each prefixed
  with its address. `relish machines logs` answers nobody, so there the
  machine's hello names it instead, for at most 64 machines: a hello can
  name any MAC, and past that strangers share `unserved.log` again. At most 64 files are open at once (the one written
  longest ago is closed, and reopened in append mode if needed), and each
  stops at 64 MiB, after which its lines only print.

### 2.5 Refusing to start beside another boot server

Two boot servers on one LAN would race to answer the same machines. So before
serving, netboot broadcasts a PXE DHCPDISCOVER, from a random
locally-administered MAC, and listens for 5 seconds (`server.rs`):

- Another boot server answering means it refuses to start.
- With `--mode-dhcp-proxy`, another DHCP server handing out addresses means
  it refuses too.
- Silence gets a warning, and it serves.
- If the probe can't run, it depends. A permission error is fatal (it needs
  root anyway). Any other failure to bind, send or receive prints "can't check
  the network … make sure no other netboot server runs on it" and carries on
  (`when_the_probe_cannot_run`). That's deliberate. The usual cause is the
  host's own DHCP client holding UDP 68 alone, and refusing then would stop
  netboot on an ordinary Linux laptop, with no fix short of stopping the
  DHCP client.

### 2.6 Asking before a wipe

The installer never wipes a disk that isn't blank on its own. The protocol
(`wipe.rs`, `image/…/ask-to-wipe`):

1. The installer posts `lsblk -nbpPo NAME,TYPE,SIZE,PTTYPE,FSTYPE,LABEL,PARTLABEL`
   for its target disk to `POST /disk?mac=…&uuid=…`. The body is capped at
   64 KiB. The reply is `202` with a 16-hex-digit ticket.
2. It polls `GET /disk/<ticket>` every 2 seconds. The answer is `wait`,
   `install`, `wipe` or `decline`. An unknown ticket is 404.
3. netboot decides:
   - a blank disk gets `install`;
   - a disk holding a node's data (a filesystem labelled `reliaburger-node`,
     below) is always asked about, `--wipe` or not (#2885);
   - a machine listed with `--wipe <MAC>` gets `wipe`;
   - otherwise the operator is asked `wipe? [y/N]` at the netboot terminal,
     and only `y` or `yes` means `wipe`;
   - no terminal, no answer within 10 minutes, or any other answer means
     `decline`.

   Questions come one at a time.
4. On `decline` the machine leaves the installed record and is remembered as
   declined for the run. The installer gives up by itself after 15 minutes,
   which counts as a decline. Either way it hands the disk to `leave-disk`
   (§2.7), which boots a disk that holds Reliaburger OS and powers anything
   else off after 60 seconds (#3023).

No route takes a decision from the machine. The machine can only report what
it sees, and the answer comes from the operator or from `--wipe`. There's no
"wipe everything" flag: each machine is named.

A node marks its own disk. Once `node.toml` is in place, `bun appliance
prepare` (and bun on each start on an appliance) relabels the data
partition's btrfs filesystem from `reliaburger-data` to `reliaburger-node`
(`NODE_DATA_LABEL`, `mark_node_disk` in `src/appliance/prepare.rs`) with
`btrfs filesystem label /`. The GPT partition name stays `reliaburger-data`.
lsblk reads the label without the btrfs driver, which the installer doesn't
carry, so the report above carries it with no mount and no extra round trip.
The installer's `holds-node` script reads the same label, and
`reliaburger.wipe=1` alone refuses a disk that holds a node, which then
boots its disk (`leave-disk`).

### 2.7 The installer

The installer is a UKI whose initrd is a small Ubuntu system
(`image/mkosi.images/installer/`). Its `install` script:

1. Fetches `SHA256SUMS` and its signature, and verifies them with the OS
   signing key built into the installer. A CI lab installer carries the run's
   throwaway key instead.
2. Picks the target disk: `reliaburger.disk=`, or the largest fixed, writable,
   non-removable disk.
3. Treats a used disk that already has a `reliaburger-data` partition as
   installed. Unless wipe or reinstall is set, it puts that disk first in the
   boot order (`boot-entry`), sets `BootNext` and reboots.
4. Otherwise asks to wipe (§2.6), or with `reliaburger.wipe=1` checks that
   the disk holds no node (`holds-node`), then runs `wipefs -a`. A disk it
   won't write (a `decline`, no answer, or a node's disk under
   `reliaburger.wipe=1`) goes to `leave-disk` instead. If the disk has a
   `reliaburger-data` partition, `leave-disk` boots it as step 3 does, so a
   node that a netboot run reached by mistake comes straight back rather
   than staying off (#3023). Any other disk, or one it can't read or make a
   boot entry for, powers off after 60 seconds: rebooting without
   `BootNext` would only network-boot the installer again. kexec would skip
   the firmware, but the installer doesn't carry kexec-tools, and it would
   have to pick a UKI itself, bypassing systemd-boot's choice and its boot
   counting; going through the firmware boots the node exactly as a
   power-on would.
5. Streams the image with `curl | tee | zstd -dc | dd oflag=direct`, hashing
   the compressed bytes on the way, so a 2 GiB machine installs a 1.7 GB image
   without holding it. A hash mismatch or failed write runs `wipefs` again and
   fails, so a tampered or half-written disk never gets a boot entry.
6. Moves the backup GPT to the end of the disk (`sgdisk -e`).
7. Replaces any old "Reliaburger OS" boot entries with one for the disk's
   systemd-boot, puts it first (`boot-entry`), and reboots. The removable-media path
   `\EFI\BOOT` stays as a fallback.

### 2.8 Without network boot

`relish image write` copies a downloaded `.raw` or `.raw.zst` image onto a
device from another computer (`src/relish/image.rs`). It needs `--yes`, and
it checks neither the image (`relish image download` did) nor the device. It
makes no firmware boot entry, so the disk boots through `\EFI\BOOT`.

## 3. Claim

### 3.1 An unclaimed machine

At boot, `reliaburger-seed.service` runs `reliaburger start prepare` until
`/etc/reliaburger/node.toml` exists (`src/appliance/prepare.rs`). Prepare
looks for a seed, in order:

1. a claimed seed, `/var/lib/reliaburger/claim/claimed.seed`;
2. the `reliaburger.seed` systemd credential;
3. an `RBSEED` stick (§3.6);
4. the `seed.toml` kept from an earlier boot.

With none, the machine is unclaimed and waits to be claimed
(`src/appliance/claim.rs`):

- **Claim key.** A self-signed certificate (`reliaburger-unclaimed`), kept in
  `/var/lib/reliaburger/claim/` (`claim.key` 0600) and reused until the
  machine is claimed.
- **Fingerprint.** `sha256:` and the hex SHA-256 of the certificate's DER. The
  short form people compare is the first 16 hex digits in four groups,
  `3f9a-12bc-77de-0a41`.
- **Console.** The tty1 status screen redraws every 5 seconds and shows the
  short claim key while the node has no name, with the hint to compare it in
  `relish machines claim`. `reliaburger-console.service` is ordered after
  none of our units: the seed unit stays activating until the claim, and a
  console ordered after it showed nothing until the key no longer mattered
  (#2161). It shares bun's launcher with prepare and bun, which installs
  bun under a lock (`/var/lib/reliaburger/bin/.install.lock`).
- **mDNS.** It announces `_rb-unclaimed._tcp.local.` (RFC 6763 caps the name
  at 15 bytes) as `reliaburger-<mac>`, with TXT `mac`, `arch` and `fp` (the
  short fingerprint). It waits up to 60 seconds for an IPv4 address before
  announcing, so `relish machines` sees a usable address. mDNS is best
  effort; claiming by address doesn't need it.
- **API.** TLS on port 9119 with the claim key, and no client authentication:
  - `GET /v1/claim` returns `{macs, arch, os_version, fingerprint}`.
  - `POST /v1/claim` takes the seed tarball, at most 1 MiB. It answers `200
    claimed`, `400 not a seed`, `409` once the machine is claimed, or `500` if
    saving failed.
  - The first valid seed wins. The server stops a second later.
- **Health.** While it waits, the boot check counts an answer on
  `:9119/v1/claim` as healthy, so an unclaimed machine isn't rolled back.

### 3.2 Claiming

`relish machines` browses mDNS for `--wait` seconds (default 3) and lists
`ADDRESS MAC ARCH CLAIM KEY`. It prefers IPv4, then routable IPv6, and never
link-local. `relish machines claim <DIR> <MAC|IP>…` (`src/relish/machines.rs`):

1. With `--create`, asks the operator to confirm the master key is backed up
   before anything is sent (§3.5).
2. Finds each machine. A MAC must have been seen on mDNS; an IP needn't.
3. Connects to `:9119` without pinning, records the certificate it was shown,
   and requires `GET /v1/claim`'s `fingerprint` to match it, and the short
   form to match what mDNS announced.
4. Asks, per machine: "Does the console of {mac} ({address}) show claim key
   {short}? [y/N]". `--trust-lan` skips the question. Without a terminal and
   without `--trust-lan` it refuses.
5. Builds the seeds. `--create` makes a new cluster from the machines, with
   the first as node 1 and a five-member council by default. Otherwise it
   joins the cluster in DIR: it opens join windows (§3.4), then mints a
   single-use join token per machine, bound to its node name, valid for
   `--ttl` (default an hour).
6. Posts each seed over TLS pinned to the full fingerprint, with a 15-second
   timeout.

### 3.3 The security model

The claim protocol trusts the LAN to deliver packets, not to be honest:

- **The claim key ties the network to the machine.** Anyone on the LAN can
  answer mDNS or port 9119. The operator compares the console's short key
  with the one relish shows, and relish then sends the seed only over TLS
  pinned to that key's full fingerprint. A machine in the middle would need a
  certificate whose 64-bit fingerprint prefix matches what the real console
  shows. `--trust-lan` gives that check up, and is for labs and CI.
- **The seed is the secret.** A join seed holds a single-use token bound to
  one node name. A create seed holds the master key (§3.5). Neither ever holds
  the root CA key: the root stays offline (#709).
- **Claim once.** A claimed machine stops serving 9119, and its seed is zeroed
  and removed once `node.toml` is in place (§3.5). A machine can't be claimed
  away from a cluster later.
- **The token never sees the master key.** A joiner enrols with its token
  through each member in turn, at `https://<member>:9117`, pinned to the CA
  fingerprint the seed names. It then fetches the master key from `GET
  /v1/cluster/master-key`, which answers only a caller presenting a node
  certificate that chains to the cluster's Node CA, isn't revoked and names a
  node that isn't retired. Like certificate renewal, only a member that
  confirms it leads answers, checking against the security state it has
  confirmed with a quorum; a follower answers 503, and the joiner asks each
  member in turn until the leader does.

### 3.4 Join windows

A node's perimeter firewall lets cluster ports through only from members,
operators and `[security] bootstrap_peers`. A machine being claimed into a
running cluster is none of those. `POST /v1/perimeter/admit {"address",
"minutes"}` opens a join window (G2):

- It needs an admin, unscoped token, and cluster admin permission under a
  `[permission]` block. It's audited as `perimeter.admitted`.
- It allows 1 to 60 minutes. relish asks for 15 on every node it can reach,
  and skips one that's down with a warning.
- While the window is open, the address counts as a bootstrap peer:
  TCP 9117 and 9443–9445, and UDP 9443–9445. Container host ports stay shut.
  Enrolment still needs the join token, and every cluster port is mTLS.

`relish cluster add --bare-metal` and `relish image seed` write stick seeds
and open no window. A machine outside the network the cluster admits
(`cluster create --network`) needs `bootstrap_peers`, and they warn about it.

### 3.5 Seeds and the prepare state machine

A seed is a gzipped tar of at most 1 MiB, with safe relative paths only
(`src/appliance/seed.rs`). Unpacked, it holds at most 64 entries and 4 MiB
of files, each at most 1 MiB; the parser adds up the sizes the tar headers
state and refuses a seed past either limit before reading the entry that
crosses it, so a body that gzip shrank a thousand to one can't fill memory. `seed.toml` (schema 1) names the `cluster`, the
`node`, the `role` (`create` or `join`), `advertise`, `peers` and
`operators`. A create seed may also set `council_size` and `faults =
"development"`. A join seed has `[join] members, ca_fingerprint, token`.
Either may carry `[upgrades] external_signing_key`.

- **A create seed** must carry `master.key`, `security-bootstrap.json` and
  `identity/bundle.committed`, and no `[join]`.
- **A join seed** must carry no `master.key` and no `council_size`.
- **Either** may carry `authorized_keys`, which only a lab image's SSH uses.

Prepare is a loop around a pure function, `next_step(seed, disk)`, so a power
cut anywhere just resumes on the next boot:

| Seed | On disk | Step |
|---|---|---|
| any | `node.toml` | Done |
| none | | NoSeed: with a claim directory (the appliance has one), wait for a claim (§3.1) and look again; without one, bun runs standalone |
| spike (`node.toml` in the seed) | | InstallLegacy: install its files as they are, then Done |
| create | no identity or no master key | InstallBootstrap |
| create | identity and master key | WriteConfig |
| join | no identity | Enrol |
| join | identity, no master key | FetchMasterKey |
| join | both | WriteConfig |

A spent, expired or mismatched token, a CA fingerprint mismatch, or an
incompatible cluster ends Enrol. Anything else is retried, backing off from
2 to 30 seconds. WriteConfig writes `node.toml` last, from the seed, with the
appliance profile's paths.

The stick's and the claimed copies of a create seed hold the master key,
which is why prepare zeroes them: when it's done, the claimed seed and the
stick's file are overwritten with zeros, flushed and only then removed. The claimed seed is also cleared on a boot that finds `node.toml`
already in place, in case the power went between the two.

The claimed seed lives in `/var/lib/reliaburger/claim`, on the Btrfs data
partition. Btrfs is copy-on-write, so an overwrite would go to new blocks and
leave the seed in the old ones. Before the claim server starts, prepare makes
the claim directory `NOCOW` (`FS_NOCOW_FL` through `FS_IOC_SETFLAGS`, what
`chattr +C` does). Files created in it inherit the flag while they're empty,
so the zeros reach the seed's own blocks. A filesystem without the flag
(tmpfs, ext4) overwrites in place anyway, and prepare carries on. Two limits
remain: an SSD or eMMC may keep the old data in cells its wear levelling
moved away from, and nothing above the device can reach those. The real
protection is that the seed lives on the disk only from the claim to the end
of prepare.

A prepared node is named after its node (#2604): `/etc/hostname` and the
running kernel's host name take `node.name` from `node.toml`, instead of the
image's `reliaburger`. Prepare does it when it writes `node.toml`, and bun
on every start on an appliance, so nodes claimed earlier are renamed too. A
name that isn't a DNS label, or a write that fails, leaves the old name.

### 3.6 The RBSEED stick

Prepare waits up to 10 seconds for `/dev/disk/by-label/RBSEED`, mounts it
read-only, and reads `seeds/<mac-with-dashes>.seed` for each of the machine's
interfaces, then `reliaburger.seed`. After a create seed succeeds it remounts
the stick read-write to zero and remove that seed. `relish cluster create
--bare-metal` writes one seed per machine under `<dir>/stick/seeds/`, with
join tokens valid for 7 days by default (seed tokens may live up to 7 days;
ordinary join tokens up to an hour).

## 4. `relish os`

### 4.1 The release channel

`appliance.yml` publishes each OS release as GitHub releases
`os-<version>-<arch>`, versioned `YYYY.WW.N`: on a dispatch on `main` with
`publish`, and every Monday at 04:00 UTC from a scheduled run on `main`, which
publishes nothing when no package changed since the last release. It also
publishes a channel,
`os-channel.json`:

```json
{"architectures":{"x86_64":{"sums":"reliaburger-os_2026.41.0.SHA256SUMS","sums_sha256":"…","tag":"os-2026.41.0-x86_64"}},"schema":1,"version":"2026.41.0"}
```

- **Signing.** `scripts/release/os_release.py channel` writes the channel as
  canonical JSON (sorted keys, no spaces). The `sign` job signs it with the
  release key, as a raw 64-byte Ed25519 signature in `os-channel.json.sig`.
  The script refuses a key whose public half isn't in `src/upgrade/keys.rs`.
- **Verification** (`src/os/channel.rs`). The parser denies unknown fields.
  Each tag and sums name must match the version, and `sums_sha256` must be the
  digest of the `SHA256SUMS` it names.
- **The image bun's formats** (#2566). Each build's `SHA256SUMS` also lists
  `reliaburger-os_<version>.compatibility.json`: what the image's bun
  printed for `bun --compatibility` (`{"protocol":62,"state":77,"version":"0.3.5"}`),
  read on the build's own architecture before a broken lab build replaces
  it, and written by `os_release.py compatibility` before the sums are
  signed. So the one signature vouches for it, and the channel's format
  doesn't change: a 0.3.4 bun, whose channel parser denies unknown fields,
  still reads a new channel, and ignores a sums entry it doesn't want.
  Releases built before 0.3.5 have no such entry.
- **Retention.** The last 8 versions are kept. A build whose packages haven't
  changed publishes nothing.

### 4.2 Commands

| Command | Does |
|---|---|
| `relish os list [--channel URL] [--key PEM]` | the newest version on the channel, and each node's |
| `relish os upgrade [VERSION] [--channel URL] [--key PEM] [--allow-downgrade]` | start a rollout, to the newest version by default, once the image's bun formats match the cluster's |
| `relish os status` | the active rollout, and the last one |
| `relish os resume [--skip-drain NODE]` | restart a paused rollout; with `--skip-drain`, reboot a node whose drain stalled without waiting on it |
| `relish os abort` | stop a rollout |
| `relish os boot-logs [--to ADDRESS[:PORT] \| --off] [--node NODE]…` | where each node streams its boot logs (#2149), or change it |

The API is `POST /v1/os/stage` and `/v1/os/rollout/{start,resume,abort}`,
all admin, and `GET /v1/os/rollout`, for any token. `GET /v1/os/boot-logs`
(any token) and `POST /v1/os/boot-logs` (unscoped admin) read and rewrite
`reliaburger/netlog.conf` on that node's own ESP (`src/os/netlog.rs`); relish
asks each node in turn, as `relish os list` does. relish reads the channel
only to pick a version. Each node checks what it downloads against the keys
its own image carries.

**The format check** (#2566). Before 1.0 a node refuses peers and state of
another format generation, so an OS image whose bun speaks other formats
than the cluster can't roll node by node: the first node back would refuse
its own state. `relish os upgrade` reads the release's signed `SHA256SUMS`
for every architecture its nodes report (checked against the release keys,
or `--key`), fetches the formats file it lists, and compares it with the
formats `/v1/version` reports, through `crate::upgrade::compatibility::format_jump`,
the comparison `relish upgrade`'s `format_change` uses. A different pair,
or a release that lists no formats file, is refused before the leader is
asked (`crate::os::format_refusal`), naming both pairs and the fresh-cluster
path (`relish netboot`, `relish machines claim`). There's no `--force`: the
nodes run the same check and can't be told to skip it. Nothing about the
check is in Raft or on the wire: `DesiredState::os_rollout` and the stage
directive are unchanged, so it needed no format bump of its own.
`relish agent upgrade-check` covers bun upgrades only, not OS images.

### 4.3 The rollout

A rollout lives in Raft as `DesiredState::os_rollout` (`src/os/rollout.rs`).

**Starting.** It refuses while a bun upgrade or another OS rollout runs. It
also refuses if any node isn't answering or isn't an appliance, or if the
target is older than a node's version and `--allow-downgrade` isn't given.
It refuses a two-voter council too, for the same reason a bun upgrade does:
taking either voter down leaves the other without a majority, so the rollout
could never move past the council (`check_council_can_roll`).

**Order.** Workers first, then council members, then the leader. A node
already on the target is skipped.

**Each node.** The leader ticks every 5 seconds and makes at most one node
transition per tick:

1. **Pending → Draining.** The node is drained (#661): the entry that moves
   it writes the OS rollout's mark in the council's cordon record (#2106)
   and a drain record (`DesiredState::drains`, set by `OS rollout <id>`,
   timed from the node's `since` when this run first drains it and kept
   through `Updating`, 30-minute timeout, never forced), so the
   drain planner moves its work as `relish drain` does (scheduler §7.7):
   surge first, never below an app's budget. An operator's own drain on the
   node is left alone and outlives the rollout. A council member moves only
   when the council can lose it and keep a majority.
2. **Draining → Updating.** Once the drain has nothing left that moves
   (`left_on`: no replica moving or still stopping, no job chunks held, and a
   fresh report from the node), the leader sends the stage directive. What's
   blocked (an app with a managed volume or a host-path mount) isn't waited
   for: the scheduler keeps it on the node through the drain and the reboot
   (#2120). Until cold moves (#657) that's every volume app, which goes down
   with the node for the reboot. A cluster with one live gossip member (the
   leader counts itself) doesn't wait on the drain at all: there's nowhere
   to move to. Nor does a node `relish os resume --skip-drain NODE` named,
   which must have stalled (audited, `skip_drain`). While a rollout runs,
   the score weighs nodes already on the target at 10 of 100 (`updated`,
   `ClusterStateCache::set_preferred_targets`), so most workloads move once
   without piling onto the first node done.
3. **Updating → Done.** The node reports the target version, healthy, on a
   blessed boot. The same entry removes the node's drain record and both
   marks: the node is uncordoned.

A node's drain record is the rollout's (`DrainOwner::OsRollout`) while the
rollout holds the node. `DrainStart`, `Uncordon` of the operator's reason
(which ends a drain, #3098) and `DecommissionNode` end with the same sync as
the rollout's entries, so `relish uncordon` ends an operator's drain there
and the rollout's is back in the same entry. The uncordon leaves a drain the
running rollout owns on a node it holds untouched, start time included;
`relish os abort` ends the rollout's.

**Pauses.** The rollout pauses, marking the node Failed, when:
- the node refuses the directive;
- the directive keeps failing for 2 minutes;
- the node reports `Failed` for this target;
- it isn't back on the target within 45 minutes.

It also pauses when a node's drain hasn't finished 30 minutes after it
started, marking the node `DrainStalled` with what's left. Unlike a failed
node, a stalled one stays cordoned and drained while the rollout is paused,
so its moves carry on and nothing comes back onto a node that's still due a
reboot (plan question 15: the rollout stays bounded and names the slow app).

**Resume and abort.** `resume` resets Failed nodes to Pending and stalled
ones to Draining with a fresh timeout, under a new rollout id. `abort` clears the rollout: nodes keep whatever version they're
on, and one mid-update finishes its reboot.

**Two Raft writes.** `OsRolloutStart` (start and resume) applies only when
no bun upgrade is active and the id has never run, and only to an empty
slot, unless its `replaces` names the paused rollout in it: a resume names
the run it resumes, so it can't replace one it never saw. `OsRolloutUpdate` (the leader's progress, and the
abort's `Aborted`) applies only to the active rollout with the same id
before it has ended. Anything else gets `CouncilResponse::Refused` with a
reason, which the handlers answer with a 409. So a step the leader computed
before an abort, written after it, is refused rather than restarting the
rollout. `relish upgrade` and `relish upgrade rollback` answer 409 while an
OS rollout runs, and a bun upgrade's own start (`UpgradeStart`) and progress
(`UpgradeUpdate`) follow the same rules. A rollback over a paused bun upgrade
names it with `ReplacesPaused::Supersede`, which archives it as aborted in the
same entry that starts the rollback, so nothing can start in between.

### 4.4 Updating one node

`POST /v1/os/stage {rollout_id, version, channel_url}` (`src/os/slot.rs`)
answers `202 updating`, `200 already_running`, or `409` if the node isn't an
appliance or is already updating to another version. Then, off the request:

1. Fetch `reliaburger-os_<version>.SHA256SUMS` and its signature, and verify
   them against the release keys and the image's own OS signing key.
2. Fetch the formats file the sums list, check its hash, and refuse the
   release unless its bun speaks this bun's formats (`CURRENT`). A release
   that lists none is refused too. Nothing has been downloaded into staging
   yet, so a refusal leaves the slots as they were; the node reports
   `Failed` with the reason, and the rollout pauses on it.
3. Download exactly three files, the UKI, `usr.<uuid>.raw.zst` and
   `usr-verity.<uuid>.raw.zst`, into a private `.incoming` directory,
   checking each one's hash, then move them into staging.
   The signed sums don't name the architecture (both builds name their files
   the same), so the node also reads the UKI's PE header and refuses one whose
   machine type (0x8664 x86_64, 0xAA64 aarch64) isn't its own. Binding the
   architecture into what is signed, by passing the channel's per-architecture
   `sums_sha256` in the directive, would change the wire format; it hasn't
   been done.
4. Run `systemd-sysupdate` with `/usr/lib/reliaburger/sysupdate.d`. It writes
   `/usr` and its verity into the inactive slot, and the UKI into
   `/EFI/Linux` with two tries left (`TriesLeft=2`). Its own verification is
   off, because bun has already checked every byte.
5. Reboot.

Every step is bounded, so staging ends in `Rebooting` or `Failed`, never in a
`Staging` only a bun restart clears: 30 s to connect, 60 s with no bytes
arriving on a download (there's no limit on a whole download), 1 MiB for
`SHA256SUMS` and its signature, 20 minutes for `systemd-sysupdate` and 2 for
the reboot command, whose child is killed when it runs over. The defaults are
`StagingTimeouts`; tests shorten them. A `Failed` node pauses the rollout with
its reason, and `resume` starts a fresh attempt. The 60 s is time without a
byte, reset by every chunk, not time since the download began; a stalled
download's reason says how many bytes arrived and how long after the request
(`download stalled for 60 s, after N bytes in T s`, #2418).

The node's progress is in `/var/lib/reliaburger/os-update.json` (Idle,
Staging, Rebooting, Failed) and in `/v1/version` as `os_version` and
`os_update`.

The file is `{"schema":1,"state":…}`: the state's own fields with a
`schema` number beside them, read as a floor (`src/schema_floor.rs`), so
the file only ever gains fields. It crosses OS releases in both
directions, as the update's own mechanism. A file that is there and that
bun can't read (a read error, no number or one below the floor, a shape or
a state name it doesn't know) is never overwritten and never read as
Idle (#3492): the slot reports `{"state":"unreadable","file":…,"reason":…}`
and refuses `POST /v1/os/stage` while the file is there. No file is Idle.
`POST /v1/os/state/set-aside` (unscoped admin, audited as
`os.state_set_aside`; `relish os set-aside --node <node>`) is the way out
on an appliance, where nobody can reach the file: the node moves it to
`os-update.json.set-aside-<UTC time>` beside it, answers `{"file",
"moved_to", "reason"}` and reports Idle at once. It takes no path, moves
nothing it can read, and is never done by bun itself. It reads the file
again first. A file that reads now (the read at start-up failed in
passing) is not moved: it is judged once, as at start-up (`judge_saved`),
the slot reports the verdict in place of `unreadable`, and the request
succeeds with `{"outcome":"reread","file":…,"moved_to":null,"reason":null,
"state":…}`, audited as `os.state_reread` and not as a set-aside. A move
answers `"outcome":"moved"`. A reader that doesn't know an `outcome` must
not take it for a success. A second
request finds a state the slot read and is refused before any file is
opened, so a saved state is never judged twice. A reader of `os_update` (the leader, `relish`)
takes a value it can't decode for `unknown`, never for Idle. The rollout
pauses at a pending node in either state before draining it, fails an
updating node that reports `unreadable` at once, and never counts an
`unknown` one done (it fails when the update's time runs out).

**Boot counting.** `reliaburger-boot-check.service` is required by
`boot-complete.target`, so `systemd-bless-boot` marks the new UKI good only
once the check passes. On a counted boot, the check passes when bun answers
as healthy *and* the node has a global IPv4 address, and both must happen
within 150 seconds of the kernel starting. Otherwise it reboots, and after
two tries systemd-boot falls back to the previous UKI, whose `usrhash` pins
the old `/usr`. Back on the old version, bun turns `Rebooting` into `Failed`
("failed its boot checks, so systemd-boot fell back"), which pauses the
rollout. Any other boot needs only bun, gets 300 seconds from the check's
start once prepare is done, and never reboots. The clock is seconds since
boot (`/proc/uptime`), not the wall clock, which jumps when it first syncs: a
machine with a flat RTC battery boots behind, and the jump would otherwise
use the budget up at once.

The check isn't ordered after the network (#2245). It used to be, behind
`network-online.target` and `reliaburger-netlog`, and that had two costs. A
version whose network never came up never started the check, so it never
failed its tries and never fell back. And every try waited for the network
before the check's clock started, which made the Wyse 3040's fallback 11 min
38 s in the 0.3.2 lab. The address is part of passing for the same reason:
bun answers on the node itself, so without it an update that breaks the
network would be kept and strand the node.

A deadline backs the check up (#2245). The check is `Type=oneshot`, which
systemd never times out, so a check stuck in a call that doesn't return, a
check that's killed, or a reboot it asks for and doesn't get would leave a
counted boot up on the trial version for good: a try is only used up when
the machine resets. `reliaburger-boot-deadline.timer` (`OnBootSec=180s`,
only when `LoaderBootCountPath` is set, enabled from `/usr`) starts a service
that reboots unless `boot-complete.target` is active. 180 s leaves the check
30 s past its budget to reboot by itself.

Both end a failed try the same way (#2143): `sync`, then
`systemctl reboot --force --force`, which reboots the kernel straight from
systemctl with no shutdown. Any shutdown could hold the try up with nothing
to cut it short. Once one starts, the deadline's timer is stopped. An
orderly one stops each unit in turn with its own timeout (bun 30 s, the
rest 90 s), and even `--force`, which skips the units, gives every process
90 s to go after SIGTERM: in QEMU, one process that ignored it held each
try 90 s past its check either way (`hung-check.sh --failing`). Neither
step may wait for good either. A broken version's stuck disk (an mmc
driver regression, a wedged Btrfs) leaves `sync` waiting in the kernel,
where no signal ends it, and systemctl syncs again before it calls
`reboot(2)`. So each runs in the background with 10 s to return, and then
the check writes `b` to `/proc/sysrq-trigger`, which reboots the kernel at
once without syncing (root can always write it, whatever `kernel.sysrq`
says; the image leaves it at Ubuntu's 176, which allows reboot from the
keyboard too). The try is used up either way.

After the sync, the reboot is a reset on a version that has already
failed. bun's Raft log is fsynced on every append
(`src/council/durable_log.rs`), so we know of nothing a reset there loses,
but our power-cut evidence doesn't cover that case yet: the storage lanes
of `qualify-power-cut-reboot.sh` don't include Raft, and
`qualify-power-cut-endurance.sh` cuts a one-node quickstart in a Lima VM,
not an appliance's Btrfs data partition on eMMC, or a council losing a
voter mid-commit. The three-Wyse smart-plug run (#2067) is what would.

The check and the deadline both reboot through a working PID 1, so a kernel
or PID 1 that hangs needs the hardware watchdog (#2582).
`system.conf.d/50-reliaburger-watchdog.conf` sets `RuntimeWatchdogSec=20s`:
PID 1 pings the device every 10 s, and when nothing does for 20 s the
hardware resets the machine, which uses the try up like any other reset. A
hang just before the deadline resets at most 20 s after the deadline would
have rebooted, so two such tries on a 3040 come to the 9 min 19 s of two
hung tries plus 40 s, about 9 min 59 s, inside S5's 10 minutes
(`test_watchdog.py`); a longer timeout wouldn't fit, and a shorter one
leaves PID 1 less slack on a loaded 2 GB machine. `RebootWatchdogSec=2min`
bounds the last phase of an orderly reboot (systemd-shutdown, after the
units: 90 s for processes after SIGTERM, then unmounting and syncing) at 2
minutes rather than systemd's 10, so a reboot into a new version that sticks
there doesn't spend S5's budget. The check's and the deadline's own reboots
skip that phase (`--force --force`, then sysrq). It's armed on every boot,
not only counted ones: a hang on a blessed version is just as stuck.

The drivers are the catch. Ubuntu's kernel package blacklists every
watchdog driver (`/usr/lib/modprobe.d/blacklist_linux_<kernel>.conf`), and a
blacklist can't be undone from another file; systemd-modules-load skips a
blacklisted module too, so naming it in `modules-load.d` does nothing. So
`mkosi.finalize` deletes two lines from that file at build time, `iTCO_wdt`
(the Intel chipset TCO timer, which `lpc_ich` creates on the 3040's Atom
x5-Z8350 and on most Intel mini PCs) and `i6300esb` (QEMU's Intel 6300ESB,
the tests' watchdog), and udev loads either when its hardware is there.
Both are in `linux-modules`, not `-extra`, on amd64 and arm64. The device
appears after PID 1 has read its settings; PID 1 opens it when it does. A
machine with neither has no `/dev/watchdog0`, and then the settings "have no
effect" (systemd-system.conf(5)): PID 1 logs nothing above debug and runs
on. `image/tests/watchdog-check.sh` boots the image with a 6300ESB and
checks that PID 1 says `Using hardware watchdog /dev/watchdog0` and the
kernel reports it active with a 20 s timeout; with `--no-device` that a VM
without one boots and stays up; with `--hang` that a kernel halted by a
crash (`kernel.panic=0`, then sysrq `c`) is reset, 24 s after the crash in
QEMU on a Mac. SIGSTOP can't stand in for a hung PID 1, since the kernel
drops it for init. Other mini PCs' timers (AMD's `sp5100_tco`, ACPI's
`wdat_wdt`) stay blacklisted until a machine we support needs one. Whether
the 3040's firmware lets `iTCO_wdt` reset it (the `NO_REBOOT` bit) is for
the Wyse lab to show.

The deadline runs the check's own script (`boot-check deadline`), so the two
agree on what a counted boot is. `LoaderBootCountPath` means systemd-boot
counted the boot, not that the entry had tries left: with no other entry on
the ESP it boots one that has none, renames it (`+0-2` to `+0-3`) and sets
the variable anyway (#2581). Both versions bad would then reboot in a loop.
A boot is out of tries when the variable names an entry with no tries left
(`+0-N`) and the ESP's `EFI/Linux` (gpt-auto mounts the ESP at `/boot`)
holds no other entry that's blessed or still has tries: systemd-boot sorts
entries with none left last, so that's the only time it boots one. It isn't
decided by how many tries this image gives an update. The tries come from
the `10-uki.transfer` of the version that staged the entry, and 0.3.0 to
0.3.2 gave three: a node updating from 0.3.2 reads `+0-3` on its third
try, a real try with the old version beside it. The last try of any update
reads `+0-2` too. `LoaderEntries` can't answer the question, since
systemd-boot strips the counters from the IDs it lists there.

On an out-of-tries boot the check says so on the console and in the
journal and exits non-zero, so `boot-complete.target` fails and the entry
is never blessed, and neither the check nor the deadline reboots: the node
stays up to be looked at. bun reads the variable and the ESP the same way
(`BootCount` in `src/os/slot.rs`), and a `Rebooting` update whose target
boots out of tries becomes `Failed`. A count that can't be read, or an ESP
that can't be listed, is a try with tries left, the side that falls back.
One case gets less than it could: a fixed version staged over a node stuck
out of tries, whose first try fails, is out of tries on its second, since
the stuck entry is no fallback. It's never blessed and stays up as
`Failed`, rather than having its health checked a second time.

Staging gives a version whose tries ran out fresh ones (#2602). After a
failed update its entry reads `+0-2`, which still matches
`10-uki.transfer`, so systemd-sysupdate counts the version installed,
writes nothing, and systemd-boot skips the entry: before the fix, the
version could never be staged on that node again, and the reboot came back
on the old version as if the new one had failed its checks. bun and
`os-stage` now delete the target's entries with no tries left before they
run sysupdate. The version is then incomplete rather than installed, and
sysupdate repairs it: the `/usr` partitions it wrote before are kept ("No
need to acquire"), and the UKI is written afresh, `+2-0`, from the files
just checked. Deleting rather than renaming to `+2-0` means the UKI that
boots is the one checked against the signed sums this time. After
sysupdate, bun refuses to reboot unless the ESP has an entry of the target
that's blessed or has tries left; the update then fails with the entry's
name and "has no tries left". `image/tests/hung-check.sh --restage`
checks it against the real sysupdate in QEMU.

bun can also save `Failed` for a target the node then runs: the reboot
command errored or ran past its 2 minutes after sysupdate had put the
target on the ESP, or bun restarted once sysupdate had installed it. A
later reboot boots the target anyway. On that boot bun treats the saved
`Failed` like `Rebooting`: a counted boot of the target is on trial, and a
blessed one (not counted) clears it to `Idle`. Otherwise the stale reason
would pause every resumed rollout again, since the leader checks a
reported failure before it counts a node done. Clearing it in `begin`
instead, when the leader directs the node to the version it runs, would be
simpler but blind: `begin` can't tell a blessed boot from one that's out of
tries, which must stay `Failed`.

That check, failure before done, starts with rollouts a 0.3.5 leader
drives. The leader updates last, so during the 0.3.4 to 0.3.5 rollout a
0.3.4 leader watches 0.3.5 nodes, and it counts a node done when it runs
the target, healthy and off trial. A 0.3.5 node that boots the target out
of tries reports exactly that, with `Failed` beside it, so a 0.3.4 leader
doesn't notice and sends the next node the same version. It needs a node
with no fallback entry, which a normal update keeps.

journald syncs its files 10 s after a write (`SyncIntervalSec=10s`, #2583),
not its default 5 minutes. Until a sync, what reaches the disk is up to the
kernel's writeback and Btrfs's commits: a reset 90 s into a hung QEMU boot
kept only its first 35 s, and wyse-1's 20-minute boot its first 12. A sync
only follows a write, so what it costs depends on how much the node logs.
We measured an idle claimed node, a one-node cluster from a create seed, in
QEMU on the 0.3.4 image, over 10 minutes after a 2-minute settle. Its
journal took one line in that time (the measuring script's own), so
journald synced once with either setting, and the disk took 1,044 writes
(13.4 MB) with the default and 1,078 (13.9 MB) with 10 s, the same within
noise: nearly all of a node's writes come from elsewhere. So the setting
stays for the whole boot rather than only until `boot-complete.target`. A
node that logs steadily pays at most one sync (an `fsync` and a header
update of the journal file) every 10 s, about 8,640 a day; a busy
multi-node cluster may log more than this one did, and the three-Wyse lab
should measure it on eMMC.

That timer alone doesn't keep a busy boot's journal. journald's timer sync
(systemd 259) starts a thread to `fsync` the files, and the next line it
writes cancels that thread if it hasn't started yet. The timer fires
anywhere in a 250 ms window after it's due, and once due, any wake-up runs
it: a line landing in the window wakes journald, the sync runs first (its
priority is higher), and the line cancels it. A boot that logs steadily
loses most of its timer syncs this way. With a heartbeat every 5 s and the
10 s timer, a probe on the console of a hung QEMU boot saw the journal file
go offline (synced) once, 14 s in, and never again before the reset at 85
s; the disk took writes only at the kernel's writeback and Btrfs's 30 s
commits. The earlier passes of `hung-check.sh --journal` (10 s lost) and
the CI failure (20 s lost, x86-64, run 46571909140) were the commit's
phase, not the architecture. So until the boot check's unit is `active` or
`failed`, `reliaburger-journal-sync.service` (from `sysinit`, after
`systemd-journal-flush`) sends journald `SIGRTMIN+1` every second, then
once more and stops. journald handles that signal after every queued line,
so only a line in the next instant can cancel its sync, and the next second
asks again; with it the same probe saw a sync and a disk write every
second, and the journal kept the heartbeat at 83 s of 84. Not
`journalctl --sync`, which waits for the `fsync` but has journald log each
request at info, onto the console; not a smaller `SyncIntervalSec=`, which
loses the same race; not `boot-complete.target`, which only a counted boot
pulls in. A check that never returns keeps the syncs going, and that's the
boot whose journal matters. After the check, a reset of a node that logs
steadily can still lose up to a Btrfs commit (about 30 s) of journal. The
test's bound is 3 s with a heartbeat every second: a second between syncs,
one more when a sync is dropped, one for a reset during an `fsync`. It
catches the old behaviour only when no commit lands in the last 3 s before
the reset, about nine runs in ten.

The 150 s and the two tries are a trade between the two ways the check can
be wrong, and on the 3040 three tries can't satisfy both. Too long, and a
broken update falls back too slowly: each try costs the budget plus about
46 s of reboot and firmware, so two tries come to about 8 min 31 s from the
reboot into the broken version, 89 s inside the 10 minutes S5 allows
(#2143), and two hung ones to about 9 min 19 s:

| Phase on a 3040 (slowest of the two lab runs) | Seconds |
|---|---|
| The reboot into the broken version, to its kernel | 49 |
| Each try: the budget, plus the check's last look (up to 6 s) | 2 × 156 |
| Each try's reboot and firmware, to the next kernel | 2 × 46 |
| The fallback boot, kernel to `bun healthy` | 58 |
| **Total** | **511** |

Only the boots outside the budget (199 s) can come in slower than
modelled; the two lab runs differed by up to 20 s on one of them.
Too short, and a slow but healthy first boot of a good update gets rolled
back. The slowest healthy start on the 3040 is about 134 s from the kernel:
the network about 66 s in, the 30 s clock wait below on a LAN with no NTP,
then bun's 38 s. Three tries would need each one under about 118 s to fit
in 10 minutes, which that boot can't make; the maintainer chose two tries
(24 November 2026), so a single bad boot still doesn't roll a good update
back. `image/tests/test_fallback_limit.py` models the Wyse's fallback from
its measured timings, reproduces both lab runs (628 s and 698 s with three
tries), and fails if the budget would leave less than a minute of the 10;
`test_time_wait.py` fails if the budget no longer covers the slowest healthy
start. CI's `os-update.sh --no-link` cuts a VM's link as it reboots into a
good update, and wants two failed tries and the fallback.

When the node streams its boot logs (#2149), `reliaburger-netlog` gives the
boot units `StandardOutput=kmsg` through runtime drop-ins. The check is
already running by then, so it writes its own lines to `/dev/kmsg` once that
drop-in exists, and they go out with the kernel's.

**Time before bun.** bun and its peers expect a node's wall clock to move
forward across restarts, so `reliaburger.service` starts after
`reliaburger-time-wait.service`, which runs
`systemd-time-wait-sync` under `timeout 30` once per boot, after the network
and `systemd-timesyncd` are up. It waits only until the first sync, so a
node that can reach NTP waits a second or two. Giving up isn't a failure
(`ExecStart=-`), so a LAN with no NTP server delays bun by 30 s, still
inside a counted boot's 90 s even on a Wyse 3040. bun isn't ordered after
`time-sync.target`: systemd's own `systemd-time-wait-sync.service` never gives up
(`TimeoutStartSec=infinity`), and if anything enabled it, a node with no NTP
would never start bun. `image/tests/test_time_wait.py` holds the units to
this.

bun starts before the boot check passes. On a boot of the target that
started counted (systemd-boot's `LoaderBootCountPath` EFI variable exists,
and it stays for the whole boot) bun leaves `Rebooting` in `os-update.json`,
reports `Idle`, and reports `os_trial: true` in `/v1/version` until
`boot-complete.target` is reached; then it saves `Idle`. While on trial the
node refuses another stage directive, which would overwrite the marker, and
the leader doesn't mark it Done. A fallback after bun started on a trial
boot is still reported as `Failed`, and the leader is still watching.

**What an update can't change.** Only the UKI and a `/usr` slot are written.
The data partition (`/etc`, `/var`, bun's state under
`/var/lib/reliaburger`) is never touched, so a fallback loses nothing.

## 5. What's deferred

- **Secure Boot** has to be off: the UKIs are unsigned, and netboot relies on
  passing a command line.
- **BIOS** firmware isn't supported, only UEFI.
- **CI builds no next version for arm64**, so the update path is tested on
  x86_64 only. A CI build can only update to its own next version, since each
  run trusts only its own throwaway key.
- **Static musl builds** of bun and relish are planned
  ([#1774](https://github.com/reliaburger/reliaburger/issues/1774)).
- **The Raft snapshot is stored in plaintext**; only the log is encrypted
  ([#1775](https://github.com/reliaburger/reliaburger/issues/1775)).
