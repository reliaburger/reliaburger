#!/bin/bash
# bun rolls an OS update (x86-64, KVM): run by .github/workflows/appliance.yml
# on lab builds, which build a second, newer version for it, and a third,
# broken one for the fallback.
#
#   os-update.sh <artefact dir> <version> <release tree> <target> <relish> [--fallback|--no-link]
#
# One appliance on the bridge LAN forms a cluster from its seed, on
# <version>, on a 7.25 GiB disk (disk.sh). The runner serves <release tree>,
# which lab-release.sh laid out like GitHub releases: the next version in
# …/releases/download/os-<next>-x86_64/ beside the lab channel in
# …/os-channel/ (and the broken version beside it), all signed with the
# throwaway key the images carry. It's what the run uploads as
# appliance-x86_64-next, so the test serves exactly what the lab gets.
# `relish os upgrade <target>` starts the rollout; the node drains, stages
# the release, lets systemd-sysupdate write the spare slot and reboots into
# it.
#
# Without --fallback, <target> is the next version, which the channel names:
# the test passes when the rollout completes and the node is healthy on it.
# Before the upgrade, `relish os boot-logs --to` turns boot logs on through
# bun (#2149): the node must say hello to `relish machines logs` on the
# runner straight away, and its boot on <target> must stream from the
# netlog.conf bun wrote. After it, `--off` must read back as off.
#
# With --fallback, <target> is the broken version, whose bun starts and
# never gets healthy (image/tests/broken-bun), so bun's launcher installs it
# as it would a bad release's. After the fallback, <version>'s launcher must
# put <version>'s own bun back, or the node never gets healthy again. Each of its two counted boots fails the boot
# check and reboots; then systemd-boot falls back to <version> by itself.
# The test passes when the node is healthy on <version> again, never was on
# <target>, and the rollout has paused on the fallback bun reported. It
# records how long the fallback took, from the reboot into <target> to bun
# healthy on <version>, and fails if that took more than the 10 minutes the
# Wyse exit test allows (S5, image/tests/fallback.sh). The node streams its
# boot logs to `relish machines logs` on the runner (#2149), as a Wyse in the
# lab does to the lab Mac: reliaburger/netlog.conf on its ESP names the
# runner. The stream must carry each of the two failed tries and bun
# healthy again on <version>.
#
# With --no-link, <target> is the next version again, but the VM's network
# link goes down (QEMU's set_link) the moment <version> reboots into it, as
# a Wyse's did in the 0.3.2 lab (#2245). The boot check doesn't wait for the
# network and wants an address on a counted boot, so both tries of <target>
# fail and systemd-boot falls back to <version>. bun can't start without an
# address (its DNS responder has nothing to bind), so the link comes back as
# the fallback boot starts; then bun must be healthy on <version> and the
# rollout must pause on the fallback bun reports. Nothing streams with the
# link down, so this mode doesn't stream, and it records the fallback's
# time without holding it to the 10 minutes.
# Needs root (the bridge), qemu-system-x86, ovmf, dnsmasq, mtools and
# /dev/kvm.
set -euo pipefail
# shellcheck source=image/tests/disk.sh
. "$(dirname "$0")/disk.sh"
# shellcheck source=image/tests/fallback.sh
. "$(dirname "$0")/fallback.sh"
usage="usage: os-update.sh <artefact dir> <version> <release tree> <target> <relish> [--fallback|--no-link]"
out=$(cd "${1:?$usage}" && pwd)
version=${2:?$usage}
tree=$(cd "${3:?$usage}" && pwd)
target=${4:?$usage}
relish=$(readlink -f "${5:?$usage}")
mode=update
case "${6:-}" in
    "") ;;
    --fallback) mode=fallback ;;
    --no-link) mode=no-link ;;
    *) echo "$usage" >&2; exit 2 ;;
esac
if [ "$mode" != fallback ]; then
    # The lab channel names the version the node updates to, signed with the
    # run's throwaway key (lab-signing-key.pub.pem, beside it). relish reads
    # it with --key, so `relish os list` must name it as the newest, and the
    # upgrade takes the newest without naming it, as the Wyse lab does.
    grep -q "\"version\":\"$target\"" "$tree/releases/download/os-channel/os-channel.json" \
        || { echo "os-update.sh: the lab channel doesn't name $target" >&2; exit 1; }
else
    # The channel doesn't name the broken version, so the upgrade names it.
    # It still takes --key: relish reads no channel for it, but checks the
    # release's signed SHA256SUMS for its bun's cluster formats (#2566), and
    # the node checks the release against its own image's key.
    [ -f "$tree/releases/download/os-$target-x86_64/reliaburger-os_$target.SHA256SUMS.sig" ] \
        || { echo "os-update.sh: no signed release for $target in $tree" >&2; exit 1; }
fi
key="$tree/lab-signing-key.pub.pem"
work=$(mktemp -d)
mac=52:54:00:42:00:31
ip=10.42.0.31

sudo ip link add rbbr0 type bridge
sudo ip addr add 10.42.0.1/24 dev rbbr0
sudo ip link set rbbr0 up
cleanup() {
    [ -n "${qemu:-}" ] && kill "$qemu" 2>/dev/null || true
    [ -n "${http:-}" ] && kill "$http" 2>/dev/null || true
    [ -n "${netlog:-}" ] && kill "$netlog" 2>/dev/null || true
    sudo pkill -f "dnsmasq.*rbbr0" || true
    sudo ip link del rbtap0 2>/dev/null || true
    sudo ip link del rbbr0 2>/dev/null || true
}
trap cleanup EXIT
sudo dnsmasq --interface=rbbr0 --bind-interfaces --port=0 \
    --dhcp-range=10.42.0.100,10.42.0.200,12h --dhcp-option=3,10.42.0.1 \
    --dhcp-host="$mac,$ip" --pid-file="$work/dnsmasq.pid" --log-facility="$work/dnsmasq.log"

# The release, where the node looks for it beside the channel.
ls -lR "$tree/releases/download"
python3 "$(dirname "$0")/../../scripts/release/no_lookup_http.py" 8000 --bind 10.42.0.1 --directory "$tree" >"$work/http.log" 2>&1 &
http=$!
channel="http://10.42.0.1:8000/releases/download/os-channel/os-channel.json"

export RELIABURGER_HOME="$work/home"
mkdir -p "$RELIABURGER_HOME"
"$relish" cluster create --bare-metal "$work/cluster" --name solo --operator 10.42.0.1 --yes "$mac@$ip"

sudo ip tuntap add rbtap0 mode tap user "$(id -un)"
sudo ip link set rbtap0 master rbbr0 up
zstd -q -d "$out/reliaburger-os_$version.raw.zst" -o "$work/disk.raw"
disk_from_image "$work/disk.raw"
if [ "$mode" = fallback ]; then
    # Boot logs to the runner (#2149): netlog.conf on the ESP, the image's
    # first partition, as `relish netboot --stream-logs` has the installer
    # write it.
    esp="$work/disk.raw@@$(( $(sfdisk -J "$work/disk.raw" | jq '.partitiontable.partitions[0].start') * 512 ))"
    printf 'target=10.42.0.1:6666\n' > "$work/netlog.conf"
    mmd -i "$esp" ::reliaburger
    mcopy -i "$esp" "$work/netlog.conf" ::reliaburger/netlog.conf
fi
# The listener: for the fallback, the netlog.conf written above; for the
# update, the one `relish os boot-logs --to` has bun write.
"$relish" machines logs --interface rbbr0 --dir "$work/netlog" >"$work/netlog.out" 2>&1 &
netlog=$!
cp /usr/share/OVMF/OVMF_VARS_4M.fd "$work/vars.fd"
seed="$work/cluster/stick/seeds/$(echo "$mac" | tr : -).seed"
log="$work/serial.log"
qemu-system-x86_64 -machine q35,accel=kvm -cpu host -smp 2 -m 2048 \
    -drive if=pflash,format=raw,readonly=on,file=/usr/share/OVMF/OVMF_CODE_4M.fd \
    -drive if=pflash,format=raw,file="$work/vars.fd" \
    -drive if=virtio,format=raw,file="$work/disk.raw" \
    -netdev tap,id=n0,ifname=rbtap0,script=no,downscript=no \
    -device "virtio-net-pci,netdev=n0,mac=$mac" \
    -smbios "type=11,value=io.systemd.credential.binary:reliaburger.seed=$(base64 -w0 < "$seed")" \
    -monitor "unix:$work/monitor,server,nowait" \
    -display none -serial "file:$log" &
qemu=$!
# The VM's network link, as its NIC sees it: QEMU's monitor, set_link.
link() {
    python3 - "$work/monitor" "$1" <<'EOF'
import socket, sys, time
s = socket.socket(socket.AF_UNIX)
s.connect(sys.argv[1])
s.sendall(f"set_link n0 {sys.argv[2]}\n".encode())
time.sleep(0.5)
s.close()
EOF
}

start=$(date +%s)
deadline=$((start + 1500))
result=fail
wait_for() {
    until "$@" >/dev/null 2>&1; do
        [ "$(date +%s)" -lt "$deadline" ] || return 1
        kill -0 "$qemu" 2>/dev/null || return 1
        sleep 2
    done
}
# wait_for, polling five times a second, for a line worth catching at once.
wait_closely() {
    until "$@" >/dev/null 2>&1; do
        [ "$(date +%s)" -lt "$deadline" ] || return 1
        kill -0 "$qemu" 2>/dev/null || return 1
        sleep 0.2
    done
}
# How many times the serial console shows a line matching $1.
seen() { grep -a -c -e "$1" "$log" 2>/dev/null || true; }
at_least() { [ "$(seen "$1")" -ge "$2" ]; }
healthy="reliaburger: bun healthy .* on OS"
# Unanchored: the serial console ends its lines with \r\n.
healthy_on() { at_least "$healthy $1" "${2:-1}"; }
on_next() { "$relish" os list --channel "$channel" --key "$key" 2>/dev/null | grep -q "solo-1 *$target"; }
newest_is_next() { "$relish" os list --channel "$channel" --key "$key" | grep -x "Newest OS release: $target" >/dev/null; }
finished() { "$relish" os status 2>/dev/null | tee "$work/status.txt" | grep -q "to $target: complete"; }
# relish answered no DHCP here, so the node's hello names its lines: they're
# under its MAC (#2390).
streamed="$work/netlog/logs/$mac.log"
streamed_seen() { grep -a -c -e "$1" "$streamed" 2>/dev/null || true; }
said_hello() { [ "$(streamed_seen "reliaburger-netlog: streaming from")" -ge 1 ]; }
boot_logs_are() { "$relish" os boot-logs 2>/dev/null | tee "$work/boot-logs.txt" | grep "^solo-1 *$1\$" >/dev/null; }
# bun on <version> reads os-update.json, finds it isn't on <target> and says
# so; the leader (the same node) pauses the rollout on it.
paused() {
    "$relish" os status 2>/dev/null | tee "$work/status.txt" \
        | grep -q "paused: solo-1: booted $version instead"
}

if [ "$mode" = update ]; then
    if wait_for healthy_on "$version" \
        && boot_logs_are off \
        && "$relish" os boot-logs --to 10.42.0.1 \
        && wait_for said_hello \
        && boot_logs_are "to 10.42.0.1:6666" \
        && newest_is_next \
        && "$relish" os upgrade --channel "$channel" --key "$key" \
        && wait_for healthy_on "$target" \
        && wait_for on_next \
        && wait_for finished \
        && "$relish" os boot-logs --off \
        && boot_logs_are off; then
        result=pass
    fi
    # The boot on <target> read the netlog.conf bun wrote on <version>.
    s_hello=$(streamed_seen "reliaburger-netlog: streaming from")
    s_target=$(streamed_seen "$healthy $target")
    detail="streamed: $s_hello hellos, healthy on $target $s_target times"
    if [ "$result" = pass ] && { [ "$s_hello" -lt 2 ] || [ "$s_target" -lt 1 ]; }; then
        result=fail
        detail="$detail, not the boot on $target"
    fi
    outcome="$result: $detail"
    title="OS update $version → $target"
elif [ "$mode" = no-link ]; then
    # The kernel's last line before the firmware: cut the link there, so
    # <target>'s boots never see one. The fourth kernel banner is the
    # fallback boot (one before the update, two tries).
    rebooting() { at_least "reboot: Restarting system" 1; }
    t_upgrade='' t_reboot='' t_back=''
    if wait_for healthy_on "$version" \
        && newest_is_next \
        && "$relish" os upgrade --channel "$channel" --key "$key" \
        && t_upgrade=$(date +%s) \
        && wait_closely rebooting \
        && link off \
        && t_reboot=$(date +%s) \
        && wait_for at_least "Linux version" 4 \
        && link on \
        && wait_for healthy_on "$version" 2 \
        && t_back=$(date +%s) \
        && wait_for paused; then
        result=pass
    fi
    failed=$(seen "reliaburger: \(bun not healthy\|no IPv4 address\) after [0-9]* s on OS $target")
    on_target=$(seen "$healthy $target")
    boots=$(seen "Linux version")
    detail="$failed failed tries, $boots boots"
    if [ "$result" = pass ] && { [ "$failed" -ne 2 ] || [ "$on_target" -ne 0 ]; }; then
        result=fail
        detail="$detail, not the two failed tries and the fallback"
    fi
    if [ -n "$t_back" ]; then
        detail="$detail, healthy on $version again $((t_back - t_reboot)) s after the reboot into $target"
    fi
    outcome="$result: $detail"
    title="OS update with no link $version → $target → $version"
else
    # Each boot starts the kernel afresh, so its banner counts them: one
    # before the update, two tries of <target>, one back on <version>.
    t_upgrade='' t_reboot='' t_back=''
    if wait_for healthy_on "$version" \
        && "$relish" os list --channel "$channel" --key "$key" \
        && "$relish" os upgrade "$target" --channel "$channel" --key "$key" \
        && t_upgrade=$(date +%s) \
        && wait_for at_least "Linux version" 2 \
        && t_reboot=$(date +%s) \
        && wait_for healthy_on "$version" 2 \
        && t_back=$(date +%s) \
        && wait_for paused; then
        result=pass
    fi
    tries=$(seen "reliaburger: bun not healthy after [0-9]* s on OS $target")
    on_broken=$(seen "$healthy $target")
    boots=$(seen "Linux version")
    # Two failed tries, never healthy on the broken version: anything
    # else isn't the fallback this test is for.
    if [ "$result" = pass ] && { [ "$tries" -ne 2 ] || [ "$on_broken" -ne 0 ]; }; then
        result=fail
    fi
    detail="$tries failed tries, $boots boots"
    # The same, as the node streamed it.
    s_tries=$(streamed_seen "reliaburger: bun not healthy after [0-9]* s on OS $target")
    s_back=$(streamed_seen "$healthy $version")
    s_rebooting=$(streamed_seen "reliaburger: counted boot failed, rebooting")
    detail="$detail; streamed: $s_tries failed tries, $s_rebooting reboots, healthy on $version $s_back times"
    if [ "$result" = pass ] && { [ "$s_tries" -ne 2 ] || [ "$s_back" -lt 2 ]; }; then
        result=fail
        detail="$detail, not the two tries and the fallback"
    fi
    if [ -n "$t_back" ]; then
        fallback=$((t_back - t_reboot))
        detail="$detail, fell back in ${fallback} s ($((fallback / 60)) min $((fallback % 60)) s) from the reboot into $target, $((t_back - t_upgrade)) s from \`relish os upgrade\`"
        if ! fallback_within_limit "$fallback"; then
            result=fail
            detail="$detail, past the ${FALLBACK_LIMIT_S} s limit"
        fi
    fi
    outcome="$result: $detail"
    title="OS fallback $version → $target → $version"
fi
elapsed=$(( $(date +%s) - start ))
echo "--- serial console ---"
cat "$log" || true
echo "--- relish machines logs ---"
cat "$work/netlog.out" || true
echo "--- relish os boot-logs ---"
cat "$work/boot-logs.txt" 2>/dev/null || true
echo "--- release server ---"
cat "$work/http.log" || true
{
    echo "### $title: $outcome; ${elapsed} s in all"
    echo '```'
    cat "$work/status.txt" 2>/dev/null || true
    grep -a -h -e "reliaburger: bun" -e "reliaburger: no IPv4" -e "reliaburger: counted boot" -e "os update" "$log" || true
    echo '```'
} | tee -a "${GITHUB_STEP_SUMMARY:-/dev/null}" # the log too, which the API serves
[ "$result" = pass ]
