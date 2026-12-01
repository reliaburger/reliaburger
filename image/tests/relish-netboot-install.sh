#!/bin/bash
# relish netboot installs a machine (x86-64, KVM): run by
# .github/workflows/appliance.yml on lab builds, with the commit's relish.
#
#   relish-netboot-install.sh <artefact dir> <version> <relish> [dhcp-proxy]
#
# The LAN is a bridge. A network namespace on it plays the home router: its
# dnsmasq hands out addresses and knows nothing about booting. The runner
# runs `relish netboot` on the bridge as a ProxyDHCP, TFTP and HTTP server,
# exactly as an operator's laptop would.
#
# With `dhcp-proxy`, it's the isolated lab's split instead (image/lab/mac/):
# there's no router namespace, the lab Mac's own dnsmasq.conf runs on the
# runner beside relish (with CI's bridge and subnet), owns UDP 67 and sends
# option 60 PXEClient, and `relish netboot --mode-dhcp-proxy` answers on UDP
# 4011 only. The test then also wants the firmware's and iPXE's requests
# answered on 4011, and its VM has QEMU's e1000e NIC instead of virtio, so
# the installer must drive an Intel NIC, as on most mini PCs (#1969). The
# firmware gets no option 43 on either port (#1970). A VM whose disk already holds a GPT
# and an ext4 filesystem, like a used Wyse with ThinOS on it, boots from the
# network (disk first, so the second boot starts the installed system). The
# installer reports the used disk, and relish wipes it because --wipe lists
# the VM's MAC: there's no terminal here to answer the question. The test
# passes once bun is healthy on it, relish has remembered the machine as
# installed, relish's log shows it decided to wipe, and relish's start-up
# probe saw the router's DHCP. It runs with --stream-logs, so the installer's
# lines and the installed system's boot-check line must also arrive as boot
# logs named by the VM's MAC, and land in <dir>/logs/<mac>.log (#2149).
#
# In router mode it then reinstalls: a second `relish netboot --reinstall`
# run, with the VM's network boot now first, so every boot asks relish. The
# installer finds Reliaburger on the disk and, told reliaburger.reinstall=1,
# reports it like any used disk instead of booting it; --wipe lets relish
# wipe it. The next boot asks relish again and gets exit, since --reinstall
# installs each machine once per run, so the VM boots the new install, on
# relish's first answer: iPXE doesn't retry it as if no server had
# answered (#2603).
# Needs root (the bridge, port 67, a loop device), qemu-system-x86, ovmf,
# dnsmasq, sfdisk, e2fsprogs and /dev/kvm.
set -euo pipefail
# shellcheck source=image/tests/disk.sh
. "$(dirname "$0")/disk.sh"
out=$(cd "${1:?usage: relish-netboot-install.sh <artefact dir> <version> <relish>}" && pwd)
version=${2:?usage}
relish=$(readlink -f "${3:?usage}")
mode=${4:-router}
case "$mode" in router|dhcp-proxy) ;; *) echo "unknown mode $mode"; exit 1 ;; esac
work=$(mktemp -d)
mac=52:54:00:42:00:21
[ -f "$out/reliaburger-os_$version.raw.zst" ] || { echo "no $version image in $out"; exit 1; }

sudo ip link add rbbr0 type bridge
sudo ip addr add 10.42.0.1/24 dev rbbr0
sudo ip link set rbbr0 up
cleanup() {
    [ -n "${qemu:-}" ] && kill "$qemu" 2>/dev/null || true
    [ -n "${server:-}" ] && sudo kill "$server" 2>/dev/null || true
    [ -f "$work/dnsmasq.pid" ] && sudo kill "$(cat "$work/dnsmasq.pid")" 2>/dev/null || true
    sudo ip netns pids rbrouter 2>/dev/null | xargs -r sudo kill 2>/dev/null || true
    sudo ip netns del rbrouter 2>/dev/null || true
    sudo ip link del rbtap0 2>/dev/null || true
    sudo ip link del rbveth0 2>/dev/null || true
    sudo ip link del rbbr0 2>/dev/null || true
}
trap cleanup EXIT
if [ "$mode" = router ]; then
    sudo ip netns add rbrouter
    sudo ip link add rbveth0 type veth peer name rbveth1
    sudo ip link set rbveth1 netns rbrouter
    sudo ip link set rbveth0 master rbbr0 up
    sudo ip -n rbrouter addr add 10.42.0.2/24 dev rbveth1
    sudo ip -n rbrouter link set rbveth1 up
    sudo ip netns exec rbrouter dnsmasq --interface=rbveth1 --bind-interfaces --port=0 \
        --dhcp-range=10.42.0.100,10.42.0.200,12h --dhcp-option=3,10.42.0.1 \
        --pid-file="$work/dnsmasq.pid" --log-dhcp --log-facility="$work/dnsmasq.log"
    netboot_mode=()
    nic=virtio-net-pci
else
    # The lab Mac's file, moved onto CI's bridge and subnet: the runner is
    # the Mac, at the subnet's .1.
    sed -e 's/^interface=en7$/interface=rbbr0/' -e 's/10\.77\.0\./10.42.0./g' \
        "$(dirname "$0")/../lab/mac/dnsmasq.conf" > "$work/lab-dnsmasq.conf"
    grep -q '^interface=rbbr0$' "$work/lab-dnsmasq.conf"
    sudo dnsmasq --conf-file="$work/lab-dnsmasq.conf" \
        --pid-file="$work/dnsmasq.pid" --log-facility="$work/dnsmasq.log"
    netboot_mode=(--mode-dhcp-proxy)
    nic=e1000e
fi

# The layout relish netboot serves: <dir>/<arch>/, iPXE in netboot/.
mkdir -p "$work/serve"
ln -s "$out" "$work/serve/x86_64"
# The log is ours to read, so the redirect stays outside sudo.
# shellcheck disable=SC2024
sudo "$relish" netboot "$work/serve" --key "$out/spike-signing-key.pub.pem" \
    --interface rbbr0 --mac "$mac" --wipe "$mac" --for 30m --stream-logs "${netboot_mode[@]}" \
    < /dev/null > "$work/netboot.log" 2>&1 &
server=$!

sudo ip tuntap add rbtap0 mode tap user "$(id -un)"
sudo ip link set rbtap0 master rbbr0 up
# A used disk: the Wyse-sized test disk (disk.sh), then a GPT with one
# partition holding an ext4 filesystem.
blank_disk "$work/used.raw" "$out/reliaburger-os_$version.raw.zst"
printf 'label: gpt\nsize=1G, type=L, name=ThinOS\n' | sfdisk -q "$work/used.raw"
loop=$(sudo losetup -fP --show "$work/used.raw")
sudo mkfs.ext4 -q -L ThinOS "${loop}p1"
sudo losetup -d "$loop"
cp /usr/share/OVMF/OVMF_VARS_4M.fd "$work/vars.fd"
# boot_vm <serial log> <disk bootindex> <network bootindex>
boot_vm() {
    qemu-system-x86_64 -machine q35,accel=kvm -cpu host -smp 2 -m 2048 \
        -drive if=pflash,format=raw,readonly=on,file=/usr/share/OVMF/OVMF_CODE_4M.fd \
        -drive if=pflash,format=raw,file="$work/vars.fd" \
        -drive if=none,id=d0,format=raw,file="$work/used.raw" \
        -device "virtio-blk-pci,drive=d0,bootindex=$2" \
        -netdev tap,id=n0,ifname=rbtap0,script=no,downscript=no \
        -device "$nic,netdev=n0,mac=$mac,bootindex=$3" \
        -display none -serial "file:$1" &
    qemu=$!
}
# wait_boot <serial log>: sets result to pass, fail, timeout or why it stopped.
wait_boot() {
    local started
    started=$(date +%s)
    result=timeout
    while [ $(( $(date +%s) - started )) -lt 900 ]; do
        if grep -q -e "reliaburger: bun healthy" -e "reliaburger: unclaimed" "$1" 2>/dev/null; then result=pass; return; fi
        if grep -q -e "reliaburger-install: FAILED" -e "reliaburger: bun not healthy" "$1" 2>/dev/null; then result=fail; return; fi
        if ! kill -0 "$qemu" 2>/dev/null; then result=exited; return; fi
        if ! sudo kill -0 "$server" 2>/dev/null; then result="relish netboot stopped"; return; fi
        sleep 5
    done
}
log="$work/serial.log"
start=$(date +%s)
boot_vm "$log" 1 2
wait_boot "$log"
elapsed=$(( $(date +%s) - start ))
if [ "$result" = pass ] && ! sudo grep -qi "$mac" "$work/serve/netboot-installed.json" 2>/dev/null; then
    result="installed, but relish netboot didn't remember the machine"
fi
# It remembers a machine only when its installer reports success with the
# install ticket relish gave it, never on the download alone.
if [ "$result" = pass ] && ! grep -q "reliaburger-install: told relish netboot this machine is installed" "$log"; then
    result="installed, but the installer didn't report it to relish netboot"
fi
if [ "$result" = pass ] && ! grep -q "$mac.* installed; it gets exit from now on" "$work/netboot.log"; then
    result="installed, but relish netboot's log doesn't show the installer's report"
fi
if [ "$result" = pass ] && ! grep -q "$mac.*: disk .*: wiping it and installing (--wipe lists it)" "$work/netboot.log"; then
    result="installed, but relish netboot's log doesn't show the used disk being wiped"
fi
# Its start-up probe should have seen the router's dnsmasq hand out addresses.
if [ "$mode" = router ] && [ "$result" = pass ] && ! grep -q "hands out addresses on rbbr0" "$work/netboot.log"; then
    result="installed, but relish netboot's probe didn't see the router's DHCP"
fi
# Beside its own DHCP server, relish should have known it was there, and
# answered the firmware and iPXE on UDP 4011, never on 67.
if [ "$mode" = dhcp-proxy ] && [ "$result" = pass ]; then
    if ! grep -q -e "this machine's DHCP server (10.42.0.1) hands out addresses on rbbr0" \
            -e "a DHCP server on this machine holds UDP 67" "$work/netboot.log"; then
        result="installed, but relish netboot didn't see the DHCP server on its own machine"
    elif ! grep "$mac (" "$work/netboot.log" | grep -v "(iPXE)" | grep -q ": ack on 4011,"; then
        result="installed, but the firmware wasn't answered on UDP 4011"
    elif ! grep -q "$mac (iPXE): ack on 4011," "$work/netboot.log"; then
        result="installed, but iPXE wasn't answered on UDP 4011"
    elif grep -q ": offer, boot" "$work/netboot.log"; then
        result="installed, but relish answered on UDP 67 beside the local DHCP server"
    fi
fi
# Boot logs (#2149): the installer streamed its own lines, and wrote the
# address onto the installed ESP, so the installed system streamed its boot
# check too. Both are named by the VM's MAC, though the router may have given
# them other addresses than iPXE's: their hello names it. relish puts the
# local time before each line (#2159), as in `09:34:29 log <mac>: …`.
streamed() { grep -q "^[0-9:]* *log $mac: .*$1" "$work/netboot.log"; }
if [ "$result" = pass ]; then
    for _ in $(seq 30); do
        streamed "reliaburger: \\(unclaimed\\|bun healthy\\)" && break
        sleep 2
    done
    if ! streamed "reliaburger-install: installed .* to "; then
        result="installed, but the installer's lines didn't arrive as boot logs from $mac"
    elif ! streamed "reliaburger-netlog: the kernel log so far"; then
        result="installed, but the kernel log so far didn't arrive as boot logs from $mac"
    elif ! streamed "reliaburger: \\(unclaimed\\|bun healthy\\)"; then
        result="installed, but the installed system's boot check didn't arrive as boot logs from $mac"
    elif ! sudo grep -q "reliaburger-install: installed .* to " "$work/serve/logs/$mac.log"; then
        result="installed, but the boot logs weren't written to logs/$mac.log"
    fi
fi
# The reinstall pass (router mode): network first, so the firmware asks
# relish on every boot, and relish must install once and then send it on.
reinstall=skipped
if [ "$mode" = router ] && [ "$result" = pass ]; then
    kill "$qemu" 2>/dev/null || true
    wait "$qemu" 2>/dev/null || true
    sudo kill "$server" 2>/dev/null || true
    while sudo kill -0 "$server" 2>/dev/null; do sleep 1; done
    # shellcheck disable=SC2024
    sudo "$relish" netboot "$work/serve" --key "$out/spike-signing-key.pub.pem" \
        --interface rbbr0 --mac "$mac" --wipe "$mac" --reinstall --for 30m \
        < /dev/null > "$work/netboot-reinstall.log" 2>&1 &
    server=$!
    log2="$work/serial-reinstall.log"
    boot_vm "$log2" 2 1
    wait_boot "$log2"
    reinstall=$result
    if [ "$reinstall" = pass ] && grep -q "already holds Reliaburger OS; booting it" "$log2"; then
        reinstall="booted the old install instead of reinstalling"
    elif [ "$reinstall" = pass ] && ! grep -q "reliaburger-install: installed .* to " "$log2"; then
        reinstall="never reinstalled"
    elif [ "$reinstall" = pass ] && ! grep -q "$mac.*: disk .*: wiping it and installing (--wipe lists it)" "$work/netboot-reinstall.log"; then
        reinstall="reinstalled, but relish netboot's log doesn't show the disk being wiped"
    elif [ "$reinstall" = pass ] && ! grep -q "installed again; it gets exit for the rest of this run" "$work/netboot-reinstall.log"; then
        reinstall="reinstalled, but relish netboot didn't say it would send the machine on"
    elif [ "$reinstall" = pass ] && [ "$(grep -c "reliaburger-install: installed .* to " "$log2")" != 1 ]; then
        reinstall="installed more than once in one --reinstall run"
    elif [ "$reinstall" = pass ] && ! grep -q "reliaburger: this machine installed already" "$log2"; then
        reinstall="reinstalled, but the next boot didn't get exit from relish netboot"
    elif [ "$reinstall" = pass ] && awk '/reliaburger: this machine installed already/ { told = 1 }
            told && /no boot script yet, retrying/ { found = 1 } END { exit !found }' "$log2"; then
        # iPXE must leave for the disk on relish's first answer (#2603).
        reinstall="told it installed already, iPXE retried instead of booting the next option"
    fi
    [ "$reinstall" = pass ] || result="first install passed; reinstall: $reinstall"
fi
echo "--- serial console ---"
cat "$log" || true
echo "--- relish netboot ---"
cat "$work/netboot.log" || true
if [ "$reinstall" != skipped ]; then
    echo "--- serial console, reinstall ---"
    cat "$log2" || true
    echo "--- relish netboot --reinstall ---"
    cat "$work/netboot-reinstall.log" || true
fi
echo "--- dnsmasq ($mode) ---"
sudo cat "$work/dnsmasq.log" || true
{
    echo "### relish netboot install ($mode): $result after ${elapsed} s (reinstall: $reinstall)"
    echo '```'
    cat "$work/netboot.log" || true
    grep -a -e "reliaburger" "$log" | grep -v "reliaburger: journal:" || true
    echo '```'
} >> "${GITHUB_STEP_SUMMARY:-/dev/stdout}"
[ "$result" = pass ]
