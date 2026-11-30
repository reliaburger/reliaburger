#!/bin/bash
# A counted boot whose boot check hangs, with the network link down, still
# uses up its tries (#2245). Run by .github/workflows/appliance.yml (x86-64,
# KVM) and by hand on an Apple silicon Mac (aarch64, HVF).
#
#   hung-check.sh <image .raw or .raw.zst> <version> [--add-deadline]
#
# The image's one UKI is renamed rb+2-0.efi on its ESP, so systemd-boot
# counts its boots as it does a staged update's (systemd-sysupdate names
# that one reliaburger-os_<version>+2-0.efi): two tries. A name that fits
# 8.3, because mtools turns the `+` of a longer one into `_`, and a copy,
# because its rename does the same. The VM's link is down from the start (QEMU's set_link before the CPU runs), as a
# Wyse's was in the 0.3.2 lab. A drop-in, passed as a system credential
# (systemd.unit-dropin.*, read by systemd-debug-generator), makes the boot
# check sleep for good on a counted boot instead of running: the stand-in
# for a check stuck in a call that never returns, which on the Wyse left
# the node on the trial version until it was power-cycled.
#
# It passes when the image's reliaburger-boot-deadline.timer forces each of
# the two tries to reboot, and the third boot starts with the entry out of
# tries (+0-N): that's when systemd-boot boots the previous version instead
# (os-update.sh --fallback and --no-link show that half, with two versions).
# Here there's no previous version, and systemd-boot still boots the one
# entry it has and counts that boot too (+0-3), so the test stops the VM
# once the third boot has started, before its own deadline. It fails when
# the second boot hasn't started 300 s in, past the 180 s deadline with time
# to spare. No cluster and no seed are needed.
#
# --add-deadline passes the deadline's units from this checkout as system
# credentials too (systemd.extra-unit.*), for an image built before them.
# Needs qemu, mtools, zstd and python3; on Linux, /dev/kvm and OVMF.
set -euo pipefail
export MTOOLS_SKIP_CHECK=1
usage="usage: hung-check.sh <image .raw or .raw.zst> <version> [--add-deadline]"
image=${1:?$usage}
version=${2:?$usage}
add_deadline=
case "${3:-}" in
    "") ;;
    --add-deadline) add_deadline=yes ;;
    *) echo "$usage" >&2; exit 2 ;;
esac
here=$(cd "$(dirname "$0")" && pwd)
units="$here/../mkosi.extra/usr/lib/systemd/system"
# shellcheck source=image/tests/disk.sh
. "$here/disk.sh"
work=$(mktemp -d "${TMPDIR:-/tmp}/hung-check.XXXXXX")
cleanup() {
    [ -n "${qemu:-}" ] && kill "$qemu" 2>/dev/null || true
    rm -f "$work/disk.raw"
}
trap cleanup EXIT

case "$image" in
    *.zst) zstd -q -d "$image" -o "$work/disk.raw" ;;
    *) cp "$image" "$work/disk.raw" ;;
esac
disk_from_image "$work/disk.raw"

# The ESP is the image's first partition; mtools reads it at its offset.
esp_offset=$(python3 - "$work/disk.raw" <<'EOF'
import struct, sys
with open(sys.argv[1], "rb") as disk:
    disk.seek(512)
    header = disk.read(92)
    entries, = struct.unpack("<Q", header[72:80])
    disk.seek(entries * 512)
    first, = struct.unpack("<Q", disk.read(128)[32:40])
print(first * 512)
EOF
)
esp="$work/disk.raw@@$esp_offset"
uki="reliaburger-os_$version.efi"
entries() { mdir -b -i "$esp" ::EFI/Linux 2>/dev/null | sed -n 's|.*/\([^/]*\.efi\)$|\1|p' | tr '\n' ' '; }
[ "$(entries)" = "$uki " ] || { echo "hung-check.sh: the ESP has $(entries), not just $uki" >&2; exit 1; }
mcopy -i "$esp" "::EFI/Linux/$uki" "$work/uki.efi"
mdel -i "$esp" "::EFI/Linux/$uki"
mcopy -i "$esp" "$work/uki.efi" "::EFI/Linux/rb+2-0.efi"
rm -f "$work/uki.efi"
[ "$(entries)" = "rb+2-0.efi " ] || { echo "hung-check.sh: the ESP has $(entries), not rb+2-0.efi" >&2; exit 1; }

# The fault: on a counted boot, the check never returns.
cat >"$work/hang.conf" <<'EOF'
[Service]
ExecStart=
ExecStart=/bin/sh -c 'if [ -e /sys/firmware/efi/efivars/LoaderBootCountPath-4a67b082-0a4c-41cf-b6c7-440b29bb8c4f ]; then echo "hung-check: the boot check hangs on this counted boot"; exec sleep infinity; fi; exec /usr/lib/reliaburger/boot-check'
EOF
credential() { printf 'type=11,value=io.systemd.credential.binary:%s=%s' "$1" "$(base64 <"$2" | tr -d '\n')"; }
creds=(-smbios "$(credential systemd.unit-dropin.reliaburger-boot-check.service "$work/hang.conf")")
if [ -n "$add_deadline" ]; then
    printf '[Unit]\nWants=reliaburger-boot-deadline.timer\n' >"$work/wants.conf"
    creds+=(-smbios "$(credential systemd.extra-unit.reliaburger-boot-deadline.timer "$units/reliaburger-boot-deadline.timer")"
        -smbios "$(credential systemd.extra-unit.reliaburger-boot-deadline.service "$units/reliaburger-boot-deadline.service")"
        -smbios "$(credential "systemd.unit-dropin.timers.target~reliaburger" "$work/wants.conf")")
fi

case "$(uname -s)-$(uname -m)" in
    Darwin-arm64)
        q="$(brew --prefix)/share/qemu"
        cp "$q/edk2-arm-vars.fd" "$work/vars.fd"
        chmod u+w "$work/vars.fd"
        machine=(qemu-system-aarch64 -machine virt -accel hvf -cpu host
            -drive "if=pflash,format=raw,readonly=on,file=$q/edk2-aarch64-code.fd")
        ;;
    Linux-x86_64)
        cp /usr/share/OVMF/OVMF_VARS_4M.fd "$work/vars.fd"
        machine=(qemu-system-x86_64 -machine q35,accel=kvm -cpu host
            -drive if=pflash,format=raw,readonly=on,file=/usr/share/OVMF/OVMF_CODE_4M.fd)
        ;;
    *) echo "hung-check.sh: runs on an Apple silicon Mac or x86-64 Linux" >&2; exit 2 ;;
esac
log="$work/serial.log"
# -S: the CPU waits until the link is down.
"${machine[@]}" -smp 2 -m 2048 -S \
    -drive "if=pflash,format=raw,file=$work/vars.fd" \
    -drive "if=virtio,format=raw,file=$work/disk.raw" \
    -netdev user,id=n0 -device virtio-net-pci,netdev=n0,romfile= \
    "${creds[@]}" \
    -monitor "unix:$work/monitor,server,nowait" \
    -display none -serial "file:$log" &
qemu=$!
monitor() {
    python3 - "$work/monitor" "$@" <<'EOF'
import socket, sys, time
for _ in range(50):
    try:
        s = socket.socket(socket.AF_UNIX)
        s.connect(sys.argv[1])
        break
    except OSError:
        time.sleep(0.1)
for command in sys.argv[2:]:
    s.sendall(f"{command}\n".encode())
    time.sleep(0.3)
s.close()
EOF
}
monitor "set_link n0 off" "cont"
start=$(date +%s)

seen() { grep -a -c -e "$1" "$log" 2>/dev/null || true; }
# Waits up to $2 s from the start for the console to show $1 at least $3
# times.
wait_seen() {
    until [ "$(seen "$1")" -ge "$3" ]; do
        [ $(($(date +%s) - start)) -lt "$2" ] || return 1
        kill -0 "$qemu" 2>/dev/null || return 1
        sleep 2
    done
}
result=fail
t_second='' t_third=''
if wait_seen "hung-check: the boot check hangs" 300 1 \
    && wait_seen "Linux version" 300 2 && t_second=$(($(date +%s) - start)) \
    && wait_seen "hung-check: the boot check hangs" 600 2 \
    && wait_seen "Linux version" 600 3 && t_third=$(($(date +%s) - start)); then
    # systemd-boot renamed the entry before this kernel started, so the ESP
    # already says how many tries are left; read it with the VM stopped.
    result=pass
fi
kill "$qemu" 2>/dev/null || true
wait "$qemu" 2>/dev/null || true
qemu=
hangs=$(seen "hung-check: the boot check hangs")
forced=$(seen "reliaburger: counted boot not complete .* forcing a reboot")
boots=$(seen "Linux version")
left=$(entries)
detail="$boots boots, $hangs hung checks, $forced forced reboots, ESP entry $left"
case "$left" in "rb+0-"[0-9]".efi ") out_of_tries=yes ;; *) out_of_tries= ;; esac
if [ "$result" = pass ] && { [ "$forced" -ne 2 ] || [ -z "$out_of_tries" ]; }; then
    result=fail
    detail="$detail, not two forced reboots and an entry out of tries"
fi
[ -n "$t_second" ] && detail="$detail; second boot $t_second s in"
[ -n "$t_third" ] && detail="$detail, third $t_third s in"
echo "--- serial console ---"
grep -a -e "Linux version" -e "hung-check:" -e "reliaburger:" -e "reboot:" "$log" || true
echo "### Hung boot check with no link on $version: $result: $detail" \
    | tee -a "${GITHUB_STEP_SUMMARY:-/dev/null}"
[ "$result" = pass ]
