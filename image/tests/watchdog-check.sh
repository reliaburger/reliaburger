#!/bin/bash
# The appliance arms the hardware watchdog (#2582). Run by
# .github/workflows/appliance.yml (x86-64, KVM) and by hand on an Apple
# silicon Mac (aarch64, HVF), one VM at a time.
#
#   watchdog-check.sh <image .raw or .raw.zst> <version> [--from-checkout]
#                     [--no-device | --hang]
#
# The VM has QEMU's Intel 6300ESB watchdog (-device i6300esb), whose driver
# Ubuntu blacklists like every watchdog driver: the image takes it off the
# blacklist (mkosi.finalize), and udev loads it after PID 1 has started. A
# unit passed as a system credential prints, on the serial console, what
# PID 1 made of it. With no mode, it passes when /dev/watchdog0 is there,
# the kernel says it's active with a 20 s timeout, systemd reports
# RuntimeWatchdogUSec=20s and RebootWatchdogUSec=2min, and PID 1's journal
# says it's using the hardware watchdog.
#
# --no-device leaves the 6300ESB out, as on a machine with no watchdog. On
# x86-64 it also boots QEMU's i440FX machine rather than q35, whose ICH9
# chipset always has an Intel TCO watchdog (iTCO_wdt). It
# passes when the settings are there, /dev/watchdog0 isn't, and the VM is
# still on its first boot 60 s after the unit ran: the settings do no harm.
#
# --hang stops everything that could ping the watchdog: once it's armed, the
# unit crashes the kernel through /proc/sysrq-trigger with kernel.panic=0,
# so the kernel halts rather than rebooting itself. A kernel or PID 1 hang
# looks the same from the watchdog's side: nobody pings. (SIGSTOP can't
# stand in for a PID 1 hang: the kernel drops SIGSTOP sent to init.) It
# passes when the VM resets by itself within 30 s of the crash, the
# timeout plus 10 s for QEMU's 6300ESB, which counts in two stages, and the
# next boot starts. A marker on the disk keeps that boot from crashing too.
#
# --from-checkout passes this checkout's system.conf.d drop-in and
# mkosi.finalize as system credentials, for an image built before them: a
# unit puts the drop-in and a blacklist the finalize script edited into
# /run, re-executes PID 1 to read the settings, and then has udev load the
# drivers, in the order a booting image does.
# Needs qemu, zstd and python3; on Linux, /dev/kvm and OVMF.
set -euo pipefail
usage="usage: watchdog-check.sh <image .raw or .raw.zst> <version> [--from-checkout] [--no-device | --hang]"
image=${1:?$usage}
version=${2:?$usage}
shift 2
from_checkout='' mode=armed
for option in "$@"; do
    case "$option" in
        --from-checkout) from_checkout=yes ;;
        --no-device) mode=no-device ;;
        --hang) mode=hang ;;
        *) echo "$usage" >&2; exit 2 ;;
    esac
done
here=$(cd "$(dirname "$0")" && pwd)
extra="$here/../mkosi.extra/usr/lib"
# shellcheck source=image/tests/disk.sh
. "$here/disk.sh"
work=$(mktemp -d "${TMPDIR:-/tmp}/watchdog-check.XXXXXX")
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

credential() { printf 'type=11,value=io.systemd.credential.binary:%s=%s' "$1" "$(base64 <"$2" | tr -d '\n')"; }
creds=()
add() { creds+=(-smbios "$(credential "$1" "$2")"); }

after=systemd-udev-trigger.service
if [ -n "$from_checkout" ]; then
    add reliaburger.watchdog.conf "$extra/systemd/system.conf.d/50-reliaburger-watchdog.conf"
    add reliaburger.finalize "$here/../mkosi.finalize"
    # The checkout's finalize script edits a copy of the image's blacklist,
    # which then shadows the image's own: modprobe reads a file in
    # /run/modprobe.d in place of one with the same name in /usr/lib. udevd
    # reads the blacklist when it starts (a --reload doesn't do it), so it's
    # restarted before the trigger.
    cat >"$work/checkout.service" <<'EOF'
[Unit]
Description=watchdog-check: this checkout's watchdog settings
After=systemd-udev-trigger.service systemd-modules-load.service
[Service]
Type=oneshot
RemainAfterExit=yes
StandardOutput=journal+console
ImportCredential=reliaburger.watchdog.conf
ImportCredential=reliaburger.finalize
ExecStart=/bin/sh -c 'mkdir -p /run/systemd/system.conf.d && cp "$${CREDENTIALS_DIRECTORY}/reliaburger.watchdog.conf" /run/systemd/system.conf.d/50-reliaburger-watchdog.conf'
ExecStart=/bin/sh -c 'root=/run/watchdog-check-root && mkdir -p $$root/usr/lib/modprobe.d $$root/etc /run/modprobe.d && cp /usr/lib/modprobe.d/blacklist_linux_*.conf $$root/usr/lib/modprobe.d/ && BUILDROOT=$$root sh "$${CREDENTIALS_DIRECTORY}/reliaburger.finalize" && cp $$root/usr/lib/modprobe.d/blacklist_linux_*.conf /run/modprobe.d/'
ExecStart=/usr/bin/systemctl daemon-reexec
ExecStart=/usr/bin/systemctl restart systemd-udevd.service
ExecStart=/usr/bin/udevadm trigger --action=add --subsystem-match=pci --subsystem-match=platform
ExecStart=/usr/bin/udevadm settle
EOF
    add systemd.extra-unit.watchdog-check-checkout.service "$work/checkout.service"
    after=watchdog-check-checkout.service
fi

# What PID 1 made of the watchdog, once the drivers are loaded: PID 1 opens
# the device on its next ping, so give it up to 30 s.
cat >"$work/report.service" <<EOF
[Unit]
Description=watchdog-check report
Wants=$after
After=$after
[Service]
Type=oneshot
StandardOutput=journal+console
ExecStart=/bin/sh -c '\\
    if [ -e /var/lib/watchdog-check-crashed ]; then echo "watchdog-check: back after the crash"; exit 0; fi; \\
    for _ in \$\$(seq 30); do [ "\$\$(cat /sys/class/watchdog/watchdog0/state 2>/dev/null)" = active ] && break; sleep 1; done; \\
    echo "watchdog-check: device \$\$(ls /dev/watchdog0 2>/dev/null || echo none)"; \\
    echo "watchdog-check: state \$\$(cat /sys/class/watchdog/watchdog0/state 2>/dev/null || echo none) timeout \$\$(cat /sys/class/watchdog/watchdog0/timeout 2>/dev/null || echo none) identity \$\$(cat /sys/class/watchdog/watchdog0/identity 2>/dev/null || echo none)"; \\
    echo "watchdog-check: \$\$(systemctl show -p RuntimeWatchdogUSec --value) runtime, \$\$(systemctl show -p RebootWatchdogUSec --value) reboot"; \\
    echo "watchdog-check: failed units: \$\$(systemctl list-units --state=failed --plain --no-legend | cut -d" " -f1 | tr "\\n" " ")"; \\
    journalctl -b _PID=1 -o cat --no-pager | grep -i "watchdog" | sed "s/^/watchdog-check: pid1: /"; \\
    echo "watchdog-check: reported"'
EOF
add systemd.extra-unit.watchdog-check-report.service "$work/report.service"
wants=watchdog-check-report.service
if [ "$mode" = hang ]; then
    cat >"$work/crash.service" <<'EOF'
[Unit]
Description=watchdog-check kernel crash
After=watchdog-check-report.service
ConditionPathExists=!/var/lib/watchdog-check-crashed
[Service]
Type=oneshot
StandardOutput=journal+console
ExecStart=/bin/sh -c 'touch /var/lib/watchdog-check-crashed && sync && echo 0 >/proc/sys/kernel/panic && echo "watchdog-check: crashing the kernel" && sleep 1 && echo c >/proc/sysrq-trigger'
EOF
    add systemd.extra-unit.watchdog-check-crash.service "$work/crash.service"
    wants="$wants watchdog-check-crash.service"
fi
printf '[Unit]\nWants=%s\n' "$wants" >"$work/multi-user.conf"
add "systemd.unit-dropin.multi-user.target~watchdog-check" "$work/multi-user.conf"

device=(-device i6300esb)
[ "$mode" = no-device ] && device=()
case "$(uname -s)-$(uname -m)" in
    Darwin-arm64)
        q="$(brew --prefix)/share/qemu"
        # Homebrew's QEMU 11 ships the variables template as
        # edk2-aarch64-vars.fd, older ones as edk2-arm-vars.fd.
        vars="$q/edk2-aarch64-vars.fd"
        [ -f "$vars" ] || vars="$q/edk2-arm-vars.fd"
        cp "$vars" "$work/vars.fd"
        chmod u+w "$work/vars.fd"
        machine=(qemu-system-aarch64 -machine virt -accel hvf -cpu host
            -drive "if=pflash,format=raw,readonly=on,file=$q/edk2-aarch64-code.fd")
        ;;
    Linux-x86_64)
        cp /usr/share/OVMF/OVMF_VARS_4M.fd "$work/vars.fd"
        chipset=q35
        [ "$mode" = no-device ] && chipset=pc
        machine=(qemu-system-x86_64 -machine "$chipset,accel=kvm" -cpu host
            -drive if=pflash,format=raw,readonly=on,file=/usr/share/OVMF/OVMF_CODE_4M.fd)
        ;;
    *) echo "watchdog-check.sh: runs on an Apple silicon Mac or x86-64 Linux" >&2; exit 2 ;;
esac
log="$work/serial.log"
# -action watchdog=reset is QEMU's default; say so, since the test needs it.
"${machine[@]}" -smp 2 -m 2048 \
    -drive "if=pflash,format=raw,file=$work/vars.fd" \
    -drive "if=virtio,format=raw,file=$work/disk.raw" \
    -netdev user,id=n0 -device virtio-net-pci,netdev=n0,romfile= \
    ${device[@]+"${device[@]}"} -action watchdog=reset \
    "${creds[@]}" \
    -display none -serial "file:$log" &
qemu=$!
start=$(date +%s)

# How many console lines show $1; 0 before QEMU has made the log.
seen() {
    local count
    count=$(grep -a -c -e "$1" "$log" 2>/dev/null) || true
    echo "${count:-0}"
}
# Waits up to $2 s from the start for the console to show $1 at least $3
# times.
wait_seen() {
    until [ "$(seen "$1")" -ge "$3" ]; do
        [ $(($(date +%s) - start)) -lt "$2" ] || return 1
        kill -0 "$qemu" 2>/dev/null || return 1
        sleep 1
    done
}
stop() {
    kill "$qemu" 2>/dev/null || true
    wait "$qemu" 2>/dev/null || true
    qemu=
}
said() { grep -a -o "watchdog-check: $1.*" "$log" | head -n 1 | tr -d '\r' || true; }

result=fail
wait_seen "watchdog-check: reported" 300 1 && result=pass
case "$mode" in
    armed)
        stop
        detail="$(said device), $(said state), $(said '[0-9a-z]* runtime'), $(seen 'watchdog-check: pid1: Using hardware watchdog') PID 1 lines saying it uses the hardware watchdog"
        if [ "$result" = pass ] && { [ "$(said device)" != "watchdog-check: device /dev/watchdog0" ] \
            || ! said state | grep -q "state active timeout 20 " \
            || [ "$(said '[0-9a-z]* runtime')" != "watchdog-check: 20s runtime, 2min reboot" ] \
            || [ "$(seen 'watchdog-check: pid1: Using hardware watchdog')" -lt 1 ]; }; then
            result=fail
            detail="$detail; not an active 20 s watchdog that PID 1 uses"
        fi
        title="Hardware watchdog armed"
        ;;
    no-device)
        # Still on its first boot a minute later: nothing reset it.
        t=$(($(date +%s) - start + 60))
        while [ $(($(date +%s) - start)) -lt "$t" ] && kill -0 "$qemu" 2>/dev/null; do sleep 2; done
        kill -0 "$qemu" 2>/dev/null || result=fail
        stop
        boots=$(seen "Linux version")
        detail="$boots boots, $(said device), $(said '[0-9a-z]* runtime')"
        if [ "$result" = pass ] && { [ "$boots" -ne 1 ] \
            || [ "$(said device)" != "watchdog-check: device none" ] \
            || [ "$(said '[0-9a-z]* runtime')" != "watchdog-check: 20s runtime, 2min reboot" ]; }; then
            result=fail
            detail="$detail; not one boot with the settings and no device"
        fi
        title="Watchdog settings with no watchdog"
        ;;
    hang)
        crashed='' back=''
        if [ "$result" = pass ]; then
            result=fail
            if wait_seen "watchdog-check: crashing the kernel" 300 1; then
                crashed=$(date +%s)
                if wait_seen "Linux version" $((crashed - start + 30)) 2; then
                    back=$(($(date +%s) - crashed))
                    wait_seen "watchdog-check: back after the crash" $((crashed - start + 300)) 1 && result=pass
                fi
            fi
        fi
        stop
        detail="$(said state), $(seen 'watchdog-check: crashing the kernel') crashes, $(seen 'Linux version') boots"
        [ -n "$back" ] && detail="$detail, the next kernel $back s after the crash"
        [ -z "$back" ] && result=fail
        title="Hung kernel reset by the watchdog"
        ;;
esac
echo "--- serial console ---"
grep -a -e "Linux version" -e "watchdog-check:" -e "i6300" -e "watchdog" "$log" || true
echo "### $title on $version: $result: $detail" | tee -a "${GITHUB_STEP_SUMMARY:-/dev/null}"
[ "$result" = pass ]
