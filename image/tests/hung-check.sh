#!/bin/bash
# What a counted boot does when it can't finish, with the network link down
# (#2245, #2581, #2583). Run by .github/workflows/appliance.yml (x86-64,
# KVM) and by hand on an Apple silicon Mac (aarch64, HVF).
#
#   hung-check.sh <image .raw or .raw.zst> <version> [--from-checkout]
#                 [--exhausted | --journal | --failing | --third-try]
#
# The image's one UKI is renamed rb+2-0.efi on its ESP, so systemd-boot
# counts its boots as it does a staged update's (systemd-sysupdate names
# that one reliaburger-os_<version>+2-0.efi): two tries. A name that fits
# 8.3, because mtools turns the `+` of a longer one into `_`, and a copy,
# because its rename does the same. With no mode, --failing and
# --third-try, a second copy, old.efi, stands for the version the update
# came from: blessed, so systemd-boot boots it once rb's tries are gone,
# and the boot check counts a try as out of tries only when there's no
# such entry (#2581). The VM's link is down from the start
# (QEMU's set_link before the CPU runs), as a Wyse's was in the 0.3.2 lab.
# A drop-in, passed as a system credential (systemd.unit-dropin.*, read by
# systemd-debug-generator), makes the boot check sleep for good on a
# counted boot instead of running: the stand-in for a check stuck in a call
# that never returns, which on the Wyse left the node on the trial version
# until it was power-cycled. No cluster and no seed are needed.
#
# With no mode, it passes when the image's reliaburger-boot-deadline.timer
# forces each of the two tries to reboot, and the third boot is old.efi's,
# uncounted, with rb's entry out of tries (+0-2): systemd-boot fell back.
# The test stops the VM once the third boot has started. It fails when the
# second boot hasn't started 300 s in, past the 180 s deadline with time to
# spare.
#
# --exhausted starts with the entry already out of tries (rb+0-2.efi) and
# no hang: that third boot, on its own (#2581). systemd-boot boots it,
# counts it (+0-3) and still sets LoaderBootCountPath. It passes when the
# boot check says the version is out of tries, and neither it nor the
# deadline reboots in the 240 s it watches: a node whose versions are both
# bad stays up to be looked at, instead of rebooting in a loop.
#
# --journal hangs the first try, as with no mode, while a heartbeat writes
# a line to the journal (and the console) every second, then resets the VM
# 90 s in, as a power cycle would (#2583). On the next boot, a unit prints
# the last heartbeat the previous boot's journal kept. It passes when that's
# within 3 s of the last one the console showed: until the boot check
# finishes, reliaburger-journal-sync has journald sync every second, a line
# can wait two of those when journald drops one, and the reset can land
# during the next fsync (image/tests/test_journald.py).
#
# --failing doesn't hang the check: it fails both tries by itself, as on a
# seeded node whose bun never answers (an empty /etc/reliaburger/node.toml,
# so the check skips prepare and waits for bun). A unit that ignores
# SIGTERM runs too, as a broken release's process might: it holds an
# orderly shutdown up for its 90 s stop timeout, and `reboot --force` for
# the 90 s systemd-shutdown gives every process, while the deadline's timer
# is already stopped. It passes when the check, not the deadline, reboots
# each try within 10 s of saying the try failed, and the third boot starts
# with the entry out of tries (#2143): a failed try ends at its budget, so
# the Wyse model in test_fallback_limit.py holds. The 10 s run to the last
# line the try's boot printed, as the reset can swallow the kernel's
# "Restarting system" (boot_console.py, #2626).
#
# --third-try is --failing's check on the third try of an update that 0.3.0
# to 0.3.2 staged with three tries (rb+1-2.efi, which systemd-boot renames
# +0-3), with old.efi beside it. It's a real try, whatever this image gives
# an update: it passes when the check reboots it, and the next boot is
# old.efi's, uncounted.
#
# --restage stages again a version whose tries ran out (#2602), with the
# link up. The image is the running version; <release dir> holds a later
# one's signed SHA256SUMS, UKI, /usr images and *signing-key.pub.pem (an
# appliance build's mkosi.output, or a downloaded release), served over
# HTTP from the host. A unit on the first boot stages the later version
# with os-stage, renames its fresh +2-0 entry +0-2, as two failed tries
# leave it, then stages it again and reboots. systemd-sysupdate counts a
# version with any entry on the ESP installed and writes it no fresh one,
# so before the fix the reboot came back on the old version, the spent
# entry skipped. It passes when the second boot runs the later version,
# from a +2-0 entry. With --from-checkout it runs this checkout's os-stage
# rather than the image's, and nothing else from the checkout.
#
# --from-checkout passes this checkout's boot check, deadline units, journal
# sync and journald settings as system credentials, for an image built
# before them: the units as systemd.extra-unit.*, the scripts and the
# settings as credentials the units import, with drop-ins that use them from
# there.
# Needs qemu, mtools, zstd and python3; on Linux, /dev/kvm and OVMF.
set -euo pipefail
export MTOOLS_SKIP_CHECK=1
usage="usage: hung-check.sh <image .raw or .raw.zst> <version> [--from-checkout] [--exhausted | --journal | --failing | --third-try | --restage <release dir>]"
image=${1:?$usage}
version=${2:?$usage}
shift 2
from_checkout='' mode=hung release=''
while [ $# -gt 0 ]; do
    case "$1" in
        --from-checkout) from_checkout=yes ;;
        --exhausted) mode=exhausted ;;
        --journal) mode=journal ;;
        --failing) mode=failing ;;
        --third-try) mode=third-try ;;
        --restage) mode=restage; release=$(cd "${2:?$usage}" && pwd); shift ;;
        *) echo "$usage" >&2; exit 2 ;;
    esac
    shift
done
here=$(cd "$(dirname "$0")" && pwd)
extra="$here/../mkosi.extra/usr/lib"
units="$extra/systemd/system"
# shellcheck source=image/tests/disk.sh
. "$here/disk.sh"
work=$(mktemp -d "${TMPDIR:-/tmp}/hung-check.XXXXXX")
cleanup() {
    [ -n "${qemu:-}" ] && kill "$qemu" 2>/dev/null || true
    [ -n "${http:-}" ] && kill "$http" 2>/dev/null || true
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
entry="rb+2-0.efi" old=old.efi
case "$mode" in
    exhausted) entry="rb+0-2.efi" old= ;;
    journal) old= ;;
    third-try) entry="rb+1-2.efi" ;;
esac
entries() { mdir -b -i "$esp" ::EFI/Linux 2>/dev/null | sed -n 's|.*/\([^/]*\.efi\)$|\1|p' | sort | tr '\n' ' '; }
[ "$(entries)" = "$uki " ] || { echo "hung-check.sh: the ESP has $(entries), not just $uki" >&2; exit 1; }
if [ "$mode" != restage ]; then
    mcopy -i "$esp" "::EFI/Linux/$uki" "$work/uki.efi"
    mdel -i "$esp" "::EFI/Linux/$uki"
    mcopy -i "$esp" "$work/uki.efi" "::EFI/Linux/$entry"
    [ -n "$old" ] && mcopy -i "$esp" "$work/uki.efi" "::EFI/Linux/$old"
    rm -f "$work/uki.efi"
    expected=$(printf '%s\n' "$entry" $old | sort | tr '\n' ' ')
    [ "$(entries)" = "$expected" ] || { echo "hung-check.sh: the ESP has $(entries), not $expected" >&2; exit 1; }
fi
# rb's entry as the ESP has it now.
rb_entry() { entries | tr ' ' '\n' | grep '^rb' || true; }

credential() { printf 'type=11,value=io.systemd.credential.binary:%s=%s' "$1" "$(base64 <"$2" | tr -d '\n')"; }
creds=()
add() { creds+=(-smbios "$(credential "$1" "$2")"); }

# The boot check the units run: the image's, or this checkout's from its
# credential: systemd turns %d into the unit's credentials directory, in a
# command it runs as well as in one it hands to `sh -c`.
check=/usr/lib/reliaburger/boot-check
import=
if [ -n "$from_checkout" ] && [ "$mode" != restage ]; then
    check='%d/reliaburger.boot-check'
    import='ImportCredential=reliaburger.boot-check'
    add reliaburger.boot-check "$extra/reliaburger/boot-check"
    add systemd.extra-unit.reliaburger-boot-deadline.timer "$units/reliaburger-boot-deadline.timer"
    add systemd.extra-unit.reliaburger-boot-deadline.service "$units/reliaburger-boot-deadline.service"
    printf '[Unit]\nWants=reliaburger-boot-deadline.timer\n' >"$work/wants.conf"
    add "systemd.unit-dropin.timers.target~reliaburger" "$work/wants.conf"
    printf '[Service]\n%s\nExecStart=\nExecStart=/bin/sh %s deadline\n' "$import" "$check" >"$work/deadline.conf"
    add "systemd.unit-dropin.reliaburger-boot-deadline.service~checkout" "$work/deadline.conf"
    # journald reads /run/systemd/journald.conf.d too, and the same name
    # there replaces the image's file. `-`: a journald that can't copy it
    # still starts.
    add reliaburger.journald.conf "$extra/systemd/journald.conf.d/50-reliaburger.conf"
    cat >"$work/journald.conf" <<'EOF'
[Service]
ImportCredential=reliaburger.journald.conf
ExecStartPre=-/bin/sh -c 'mkdir -p /run/systemd/journald.conf.d && cp "$${CREDENTIALS_DIRECTORY}/reliaburger.journald.conf" /run/systemd/journald.conf.d/50-reliaburger.conf'
EOF
    add "systemd.unit-dropin.systemd-journald.service~checkout" "$work/journald.conf"
    add reliaburger.journal-sync "$extra/reliaburger/journal-sync"
    add systemd.extra-unit.reliaburger-journal-sync.service "$units/reliaburger-journal-sync.service"
    printf '[Service]\nImportCredential=reliaburger.journal-sync\nExecStart=\nExecStart=/bin/sh %%d/reliaburger.journal-sync\n' \
        >"$work/journal-sync.conf"
    add "systemd.unit-dropin.reliaburger-journal-sync.service~checkout" "$work/journal-sync.conf"
    printf '[Unit]\nWants=reliaburger-journal-sync.service\n' >"$work/sysinit.conf"
    add "systemd.unit-dropin.sysinit.target~reliaburger" "$work/sysinit.conf"
fi

if [ "$mode" = restage ]; then
    # The later version and the key its SHA256SUMS is signed with, served
    # from the host, which QEMU's user network reaches at 10.0.2.2.
    sums=$(cd "$release" && ls reliaburger-os_*.SHA256SUMS)
    target=${sums#reliaburger-os_}
    target=${target%.SHA256SUMS}
    keyfile=$(ls "$release"/*signing-key.pub.pem | head -n 1)
    # The server binds port 0 itself and says which port it got: a port
    # probed and released here could be another process's by the time the
    # server bound it (#3030). no_lookup_http.py flushes that line itself,
    # and binds without a reverse lookup of 127.0.0.1 (#3051).
    python3 "$here/../../scripts/release/no_lookup_http.py" --bind 127.0.0.1 --directory "$release" 0 >"$work/http.log" 2>&1 &
    http=$!
    port=
    for _ in $(seq 1 100); do
        port=$(sed -n 's/^Serving HTTP on .* port \([0-9][0-9]*\) .*/\1/p' "$work/http.log")
        [ -n "$port" ] && break
        kill -0 "$http" 2>/dev/null || break
        sleep 0.1
    done
    [ -n "$port" ] || { echo "hung-check: the release server never started: $(cat "$work/http.log")" >&2; exit 1; }
    stage=/usr/lib/reliaburger/os-stage
    if [ -n "$from_checkout" ]; then
        stage='$CREDENTIALS_DIRECTORY/hung-check.os-stage'
        add hung-check.os-stage "$extra/reliaburger/os-stage"
    fi
    add hung-check.key "$keyfile"
    {
        echo '. /usr/lib/os-release'
        echo 'echo "hung-check: running $IMAGE_VERSION"'
        echo "[ \"\$IMAGE_VERSION\" = $target ] && exit 0"
        echo "stage() { bash $stage http://10.0.2.2:$port $target \"\$CREDENTIALS_DIRECTORY/hung-check.key\"; }"
        echo 'linux=/boot/EFI/Linux'
        echo 'stage || { echo "hung-check: the first stage failed"; exit 1; }'
        echo "mv \"\$linux/reliaburger-os_$target+2-0.efi\" \"\$linux/reliaburger-os_$target+0-2.efi\" || exit 1"
        echo 'echo "hung-check: spent: $(ls $linux | tr "\n" " ")"'
        echo 'stage || echo "hung-check: the second stage failed"'
        echo 'echo "hung-check: staged again: $(ls $linux | tr "\n" " ")"'
        echo 'sync'
        echo 'systemctl reboot'
    } >"$work/restage"
    add hung-check.restage "$work/restage"
    printf '%s\n' '[Unit]' 'Description=hung-check: stage a spent version again' \
        'Wants=network-online.target' 'After=network-online.target' \
        '[Service]' 'Type=oneshot' 'ImportCredential=hung-check.*' 'StandardOutput=journal+console' \
        'ExecStart=/bin/sh -c '"'"'exec bash "$${CREDENTIALS_DIRECTORY}/hung-check.restage"'"'" \
        >"$work/restage.service"
    printf '[Unit]\nWants=hung-check-restage.service\n' >"$work/multi-user.conf"
    add systemd.extra-unit.hung-check-restage.service "$work/restage.service"
    add "systemd.unit-dropin.multi-user.target~hung-check" "$work/multi-user.conf"
elif [ "$mode" = exhausted ]; then
    printf '[Service]\n%s\nExecStart=\nExecStart=/bin/sh %s\n' "$import" "$check" >"$work/check.conf"
elif [ "$mode" = failing ] || [ "$mode" = third-try ]; then
    cat >"$work/stuck.service" <<'EOF'
[Unit]
Description=hung-check process that ignores SIGTERM
[Service]
ExecStart=/bin/sh -c 'trap "" TERM; while :; do sleep 1; done'
EOF
    printf '[Unit]\nWants=hung-check-stuck.service\n' >"$work/multi-user.conf"
    add systemd.extra-unit.hung-check-stuck.service "$work/stuck.service"
    add "systemd.unit-dropin.multi-user.target~hung-check" "$work/multi-user.conf"
    # A seeded node's config, so the check waits for a bun that never
    # answers. The disk is this run's copy.
    printf '[Service]\n%s\nExecStart=\nExecStart=/bin/sh -c '"'"'mkdir -p /etc/reliaburger && touch /etc/reliaburger/node.toml && exec /bin/sh %s'"'"'\n' \
        "$import" "$check" >"$work/check.conf"
elif [ "$mode" != restage ]; then
    # The fault: on a counted boot, the check never returns.
    cat >"$work/check.conf" <<EOF
[Service]
$import
ExecStart=
ExecStart=/bin/sh -c 'if [ -e /sys/firmware/efi/efivars/LoaderBootCountPath-4a67b082-0a4c-41cf-b6c7-440b29bb8c4f ]; then echo "hung-check: the boot check hangs on this counted boot"; exec sleep infinity; fi; exec /bin/sh $check'
EOF
fi
[ "$mode" = restage ] || add systemd.unit-dropin.reliaburger-boot-check.service "$work/check.conf"

if [ "$mode" = journal ]; then
    # Info lines, which journald doesn't sync to the disk early by itself
    # (it does for crit and worse). Every second, so the bound below can be
    # as tight as the boot's syncs, also a second apart.
    cat >"$work/heartbeat.service" <<'EOF'
[Unit]
Description=hung-check heartbeat
[Service]
StandardOutput=journal+console
SyslogIdentifier=heartbeat
ExecStart=/bin/sh -c 'while :; do read -r up _ </proc/uptime; echo "hung-check: alive $${up%%.*}"; sleep 1; done'
EOF
    cat >"$work/previous.service" <<'EOF'
[Unit]
Description=hung-check previous boot's journal
After=systemd-journal-flush.service
[Service]
Type=oneshot
StandardOutput=journal+console
SyslogIdentifier=previous
ExecStart=/bin/sh -c 'last=$$(journalctl -b -1 -t heartbeat -o cat --no-pager 2>/dev/null | tail -n 1); echo "hung-check: the previous boot journal ends at: $${last:-nothing}"'
EOF
    printf '[Unit]\nWants=hung-check-heartbeat.service hung-check-previous.service\n' >"$work/multi-user.conf"
    add systemd.extra-unit.hung-check-heartbeat.service "$work/heartbeat.service"
    add systemd.extra-unit.hung-check-previous.service "$work/previous.service"
    add "systemd.unit-dropin.multi-user.target~hung-check" "$work/multi-user.conf"
fi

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
if [ "$mode" = restage ]; then
    monitor "cont"
else
    monitor "set_link n0 off" "cont"
fi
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
# Waits until $1 s from the start, failing if the VM has gone.
wait_until() {
    while [ $(($(date +%s) - start)) -lt "$1" ]; do
        kill -0 "$qemu" 2>/dev/null || return 1
        sleep 2
    done
}
stop() {
    kill "$qemu" 2>/dev/null || true
    wait "$qemu" 2>/dev/null || true
    qemu=
}
result=fail
case "$mode" in
    hung)
        t_second='' t_third=''
        if wait_seen "hung-check: the boot check hangs" 300 1 \
            && wait_seen "Linux version" 300 2 && t_second=$(($(date +%s) - start)) \
            && wait_seen "hung-check: the boot check hangs" 600 2 \
            && wait_seen "Linux version" 600 3 && t_third=$(($(date +%s) - start)); then
            # systemd-boot renamed the entry before this kernel started, so
            # the ESP already says how many tries are left; read it with the
            # VM stopped.
            result=pass
        fi
        stop
        hangs=$(seen "hung-check: the boot check hangs")
        forced=$(seen "reliaburger: counted boot not complete .* forcing a reboot")
        boots=$(seen "Linux version")
        left=$(rb_entry)
        detail="$boots boots, $hangs hung checks, $forced forced reboots, ESP entries $(entries)"
        # Two hangs: the third boot, old.efi's, wasn't counted.
        if [ "$result" = pass ] && { [ "$forced" -ne 2 ] || [ "$hangs" -ne 2 ] \
            || [ "$left" != "rb+0-2.efi" ]; }; then
            result=fail
            detail="$detail, not two forced reboots, then old.efi with rb+0-2.efi"
        fi
        [ -n "$t_second" ] && detail="$detail; second boot $t_second s in"
        [ -n "$t_third" ] && detail="$detail, third $t_third s in"
        title="Hung boot check with no link"
        ;;
    failing)
        if wait_seen "Linux version" 300 2 && wait_seen "Linux version" 600 3; then
            result=pass
        fi
        stop
        boots=$(seen "Linux version")
        failed=$(seen "reliaburger: counted boot failed, rebooting")
        forced=$(seen "reliaburger: counted boot not complete .* forcing a reboot")
        left=$(entries)
        # Kernel seconds from each try's "counted boot failed" to the last
        # line its boot printed: the reset can swallow the console's last
        # lines, "reboot: Restarting system" among them (#2626).
        gaps=$(python3 "$here/boot_console.py" gaps "$log" || true)
        slow=$(for gap in $gaps; do [ "$gap" -le 10 ] || echo "$gap"; done)
        detail="$boots boots, $failed failed tries rebooted by the check (after ${gaps:-no} s), $forced by the deadline, ESP entries $(entries)"
        if [ "$result" = pass ] && { [ "$failed" -ne 2 ] || [ "$forced" -ne 0 ] \
            || [ "$(echo $gaps | wc -w)" -ne 2 ] || [ -n "$slow" ] || [ "$(rb_entry)" != "rb+0-2.efi" ]; }; then
            result=fail
            detail="$detail, not two tries the check rebooted within 10 s, then old.efi with rb+0-2.efi"
        fi
        title="Failed boot check with no link"
        ;;
    third-try)
        # The try fails at 150 s; the next boot starts a few seconds later.
        if wait_seen "Linux version" 300 2; then
            result=pass
        fi
        # Long enough to see the second boot isn't counted: its check
        # starts in seconds, and a counted one would say it failed.
        wait_until $(($(date +%s) - start + 60)) || true
        stop
        boots=$(seen "Linux version")
        failed=$(seen "reliaburger: counted boot failed, rebooting")
        said=$(seen "reliaburger: .* is out of tries")
        detail="$boots boots, $failed failed tries rebooted, $said out-of-tries reports, ESP entries $(entries)"
        if [ "$result" = pass ] && { [ "$failed" -ne 1 ] || [ "$said" -ne 0 ] || [ "$boots" -ne 2 ] \
            || [ "$(rb_entry)" != "rb+0-3.efi" ]; }; then
            result=fail
            detail="$detail, not one try rebooted by the check, then old.efi with rb+0-3.efi"
        fi
        title="Third try of an update staged with three tries"
        ;;
    exhausted)
        # Past the deadline's 180 s, with time to spare.
        wait_until 240 && result=pass
        stop
        boots=$(seen "Linux version")
        said=$(seen "reliaburger: .* is out of tries")
        rebooted=$(seen "reboot: Restarting\|forcing a reboot\|counted boot failed, rebooting")
        left=$(entries)
        detail="$boots boots, $said out-of-tries reports, $rebooted reboots, ESP entries $left"
        if [ "$result" = pass ] && { [ "$said" -lt 1 ] || [ "$boots" -ne 1 ] || [ "$rebooted" -ne 0 ] \
            || [ "$left" != "rb+0-3.efi " ]; }; then
            result=fail
            detail="$detail, not one boot that says so, no reboot and rb+0-3.efi"
        fi
        title="Boot with no tries left and no link"
        ;;
    restage)
        wait_seen "hung-check: running $target" 900 1 && result=pass
        stop
        boots=$(seen "Linux version")
        detail="$boots boots, ESP entries $(entries)"
        if [ "$result" != pass ]; then
            detail="$detail, never running $target"
        elif ! grep -a -q "hung-check: staged again: .*reliaburger-os_$target+2-0.efi" "$log"; then
            result=fail
            detail="$detail, but staging again didn't leave a +2-0 entry"
        fi
        title="Staging $target again after its tries ran out"
        ;;
    journal)
        reset_at=90
        heard=''
        if wait_seen "hung-check: the boot check hangs" 120 1 && wait_until "$reset_at"; then
            # The last heartbeat the console showed before the reset.
            heard=$(grep -a -o "hung-check: alive [0-9]*" "$log" | tail -n 1 | sed 's/.* //')
            monitor "system_reset"
            wait_seen "hung-check: the previous boot journal ends at" 300 2 && result=pass
        fi
        stop
        kept=$(grep -a -o "hung-check: the previous boot journal ends at: .*" "$log" | tail -n 1 \
            | sed -n 's/.*hung-check: alive \([0-9]*\).*/\1/p')
        detail="the console's last heartbeat ${heard:-none} s in, the journal's ${kept:-none} s in"
        if [ "$result" = pass ] && { [ -z "$heard" ] || [ -z "$kept" ] || [ "$kept" -lt $((heard - 3)) ]; }; then
            result=fail
            detail="$detail, more than 3 s lost"
        fi
        title="Journal of a hung boot after a reset"
        ;;
esac
# A boot that ended before any of Reliaburger's units printed a line reset
# before the boot check ran: on a counted boot, a try spent by something
# else (#2626).
early=$(python3 "$here/boot_console.py" early "$log" 2>/dev/null || echo 0)
[ "$early" -eq 0 ] || detail="$detail; $early boots reset before Reliaburger's units ran"
echo "--- serial console ---"
if [ "$result" = pass ]; then
    grep -a -e "Linux version" -e "hung-check:" -e "reliaburger:" -e "reboot:" -e "os-stage:" \
        -e "Rebooting immediately" -e "FAILED" "$log" || true
else
    # All of it, so a failure says what reset the VM, not just that it did.
    cat -v "$log"
fi
echo "### $title on $version: $result: $detail" | tee -a "${GITHUB_STEP_SUMMARY:-/dev/null}"
[ "$result" = pass ]
