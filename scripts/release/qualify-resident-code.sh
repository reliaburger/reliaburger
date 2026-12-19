#!/usr/bin/env bash
# Check that Bun's locked code stays in memory under memory pressure (#3012).
#
# Bun locks its code at startup (src/bun/resident_code.rs) so the agent loop
# never waits on the disk for an instruction. At startup the lock always
# looks right. The 0.4.0 gate found it failing later: with the kernel's
# default vm.compact_unevictable_allowed = 1, memory compaction split the
# large page-cache folios holding Bun's code, the split unmapped them despite
# the lock, reclaim took them, and the tokio workers then stalled on
# instruction fetches. smaps still showed the mapping locked; only its Rss
# had fallen below its Size. So this runs Bun, presses on memory for a
# while, and samples Bun's smaps throughout with resident_code.py.
#
# It passes when Bun's threads take no major fault while it presses and no
# locked file mapping is short by more than 512 kB. The kernel never counts
# a large folio as locked unless the whole of it is mapped in the locked
# range, so a folio running past the end of a mapping, or one whose pages
# were partly copied on write (the RELRO data), can go; on a 2 MiB-aligned
# release Bun that was 32 to 180 kB, and Bun never touched it. The measured runs
# (2 GiB Ubuntu 26.04 VM, kernel 7.0): the 0.4.0 candidate with the
# kernel's default lost 56 MB and took 611 major faults; with the setting
# at 0 it lost 0.5 to 1 MB and took 1 and 18, from folios its 64
# KiB-aligned segments let straddle a 2 MiB boundary; a 2 MiB-aligned build
# with the setting at 0 lost 32 to 180 kB and took none (two runs each).
#
# It needs root on a Linux host it may load hard: a throwaway VM, never the
# shared reliaburger-test one. It changes no sysctl itself; give the host
# the setting a node gets (the appliance's file, which the quickstart VM
# writes too). Bun must sit on a disk filesystem, not tmpfs: Ubuntu 26.04's
# /tmp is tmpfs, whose pages reclaim can't drop, so use /var/tmp.
#
#   limactl create --name rb-resident --cpus 2 --memory 2 --disk 20 \
#       --mount-none --tty=false template:ubuntu-26.04
#   limactl start rb-resident
#   limactl shell rb-resident mkdir -p /var/tmp/rb
#   limactl copy image/mkosi.extra/usr/lib/sysctl.d/60-reliaburger-memory.conf \
#       scripts/release/qualify-resident-code.sh scripts/release/resident_code.py \
#       BUN rb-resident:/var/tmp/rb/
#   limactl shell rb-resident sudo sh -c \
#       'cp /var/tmp/rb/60-reliaburger-memory.conf /etc/sysctl.d/ && sysctl --system'
#   limactl shell rb-resident sudo bash /var/tmp/rb/qualify-resident-code.sh \
#       --throwaway /var/tmp/rb/bun
#   limactl delete --force rb-resident
#
# With --expect-loss it checks the opposite, on a host left at the kernel's
# default of 1: that the pressure does unmap locked code, so a pass without
# the setting means the pressure was too light, not that the code is safe.
#
# Usage:
#   qualify-resident-code.sh --throwaway [--seconds N] [--hog-percent P]
#                            [--expect-loss] BUN
#
#   --throwaway     required: says this host may be loaded hard
#   --seconds N     how long to press (default 900; a measured 2 GiB VM
#                   lost locked code within 15 minutes at the default)
#   --hog-percent P anonymous memory to hold, as a share of MemTotal
#                   (default 56: the measured run's 1150 MiB of 2 GiB)
#   --expect-loss   pass only if some locked code went (see above)
#
# Exits 0 on a pass, 1 on a fail and 2 on a usage or setup error. The
# samples go to stdout.
set -euo pipefail

seconds=900
hog_percent=56
expect_loss=0
throwaway=0
while [[ $# -gt 0 ]]; do
    case "$1" in
        --seconds) seconds=${2:-}; shift 2 ;;
        --hog-percent) hog_percent=${2:-}; shift 2 ;;
        --expect-loss) expect_loss=1; shift ;;
        --throwaway) throwaway=1; shift ;;
        -h|--help) sed -n '2,/^set -euo/p' "$0" | sed '$d; s/^# \{0,1\}//'; exit 0 ;;
        -*) echo "qualify-resident-code: unknown option $1" >&2; exit 2 ;;
        *) break ;;
    esac
done
[[ $# -eq 1 ]] || { echo "usage: $0 --throwaway [--seconds N] [--hog-percent P] [--expect-loss] BUN" >&2; exit 2; }
bun=$(readlink -f "$1")
here=$(cd "$(dirname "$0")" && pwd)
checker="$here/resident_code.py"

fail_setup() { echo "qualify-resident-code: $*" >&2; exit 2; }
[[ $throwaway -eq 1 ]] || fail_setup "it loads this host hard; run it in a throwaway VM and pass --throwaway"
[[ $(uname -s) == Linux ]] || fail_setup "needs Linux"
[[ $(id -u) -eq 0 ]] || fail_setup "needs root: Bun locks its code with CAP_IPC_LOCK"
[[ -x $bun ]] || fail_setup "$bun isn't an executable"
[[ -f $checker ]] || fail_setup "resident_code.py must sit beside this script"
[[ $seconds =~ ^[0-9]+$ && $seconds -ge 60 ]] || fail_setup "--seconds must be at least 60"
[[ $hog_percent =~ ^[0-9]+$ && $hog_percent -ge 10 && $hog_percent -le 80 ]] \
    || fail_setup "--hog-percent must be 10 to 80"
command -v systemd-run >/dev/null || fail_setup "needs systemd-run"

setting=$(cat /proc/sys/vm/compact_unevictable_allowed 2>/dev/null || echo absent)
echo "vm.compact_unevictable_allowed = $setting"
if [[ $expect_loss -eq 0 && $setting != 0 && $setting != absent ]]; then
    fail_setup "vm.compact_unevictable_allowed is $setting here; a node sets 0 \
(image/mkosi.extra/usr/lib/sysctl.d/60-reliaburger-memory.conf), so install that first, or pass --expect-loss"
fi
if [[ $expect_loss -eq 1 && $setting != 1 ]]; then
    fail_setup "--expect-loss needs the kernel's default vm.compact_unevictable_allowed = 1, not $setting"
fi

unit=rb-resident-code-$$
work=$(mktemp -d /var/tmp/rb-resident.XXXXXX)
pids=()
cleanup() {
    # Only the PIDs this script started, then the unit it named.
    for pid in "${pids[@]}"; do kill "$pid" 2>/dev/null || true; done
    for pid in "${pids[@]}"; do wait "$pid" 2>/dev/null || true; done
    systemctl stop "$unit" 2>/dev/null || true
    systemctl reset-failed "$unit" 2>/dev/null || true
    rm -rf "$work"
}
trap cleanup EXIT
trap 'exit 1' INT TERM

# Bun on the process runtime with the default state directories (the host
# is throwaway), as a node runs it: root and protected from the OOM killer,
# which takes the hog instead.
systemd-run --unit="$unit" --quiet -p OOMScoreAdjust=-900 -p LimitNOFILE=1048576 \
    "$bun" --runtime process --listen 127.0.0.1:29917
pid=""
for _ in $(seq 1 120); do
    pid=$(systemctl show -p MainPID --value "$unit")
    if [[ -n $pid && $pid != 0 ]] && journalctl -u "$unit" --no-pager -q | grep -q "keeping its code resident"; then
        break
    fi
    sleep 1
done
journalctl -u "$unit" --no-pager -q | grep -E "code resident|compact_unevictable|not locking|paged out" || true
[[ -n $pid && $pid != 0 ]] || fail_setup "bun didn't start"
journalctl -u "$unit" --no-pager -q | grep -q "keeping its code resident" \
    || fail_setup "bun never said its code was locked"

# Locked pages the kernel can't count as locked (see the top).
allow_kb=512
sample() {
    echo "=== $(date +%T) $1"
    python3 "$checker" --allow-kb "$allow_kb" "/proc/$pid/smaps"
}
major_faults() { awk '{ sum += $12 } END { print sum }' /proc/"$pid"/task/*/stat; }
sample start || fail_setup "bun's locked code wasn't all resident even at startup"
faults_before=$(major_faults)

# The pressure: anonymous memory held by a process the OOM killer prefers,
# a file larger than what's left read over and over, so reclaim has page
# cache to chew on, and a writer that syncs, so dirty pages queue behind the
# disk. The measured #3012 runs added runc jobs and fio; this is the part
# that reproduced the loss.
total_kib=$(awk '/^MemTotal:/ { print $2 }' /proc/meminfo)
hog_mib=$((total_kib * hog_percent / 100 / 1024))
reader_mib=$((total_kib / 4 / 1024))
echo "pressing for $seconds s: ${hog_mib} MiB held, a ${reader_mib} MiB file read in a loop, synced writes"
python3 -c "
import os, time
open('/proc/self/oom_score_adj', 'w').write('1000')
block = bytearray($hog_mib * 1024 * 1024)
for offset in range(0, len(block), 4096):
    block[offset] = 1
time.sleep($seconds + 60)
" & pids+=($!)
dd if=/dev/urandom of="$work/read.dat" bs=1M count="$reader_mib" status=none
end=$((SECONDS + seconds))
( while [[ $SECONDS -lt $end ]]; do cat "$work/read.dat" >/dev/null; done ) & pids+=($!)
( while [[ $SECONDS -lt $end ]]; do
      dd if=/dev/zero of="$work/write.dat" bs=1M count=64 conv=fdatasync status=none
  done ) & pids+=($!)

short=0
while [[ $SECONDS -lt $end ]]; do
    sleep 30
    kill -0 "$pid" 2>/dev/null || { echo "bun exited under the pressure" >&2; exit 1; }
    if ! sample "under pressure"; then
        short=$((short + 1))
        # --expect-loss has its answer at the first loss.
        [[ $expect_loss -eq 0 ]] || break
    fi
done
sample end || short=$((short + 1))
faults=$(( $(major_faults) - faults_before ))
echo "major faults across bun's threads while pressed: $faults"

if [[ $expect_loss -eq 1 ]]; then
    if [[ $short -gt 0 || $faults -gt 0 ]]; then
        echo "PASS: the pressure unmapped locked code with vm.compact_unevictable_allowed = 1 ($short short sample(s), $faults major fault(s))"
        exit 0
    fi
    echo "FAIL: no locked code went with vm.compact_unevictable_allowed = 1; press harder or longer"
    exit 1
fi
if [[ $short -gt 0 || $faults -gt 0 ]]; then
    echo "FAIL: bun's locked code went under pressure: $short short sample(s), $faults major fault(s)"
    exit 1
fi
echo "PASS: bun's locked code stayed resident for $seconds s of memory pressure, with no major fault"
