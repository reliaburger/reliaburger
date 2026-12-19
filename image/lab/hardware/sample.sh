#!/usr/bin/env bash
# The hardware lane's soak sampler: one CSV row per node per interval, over
# SSH as root, for the soak step of run-lab.sh (#2656, #2628). It reads
# memory, Bun's RSS, sectors written to the system disk, disk use, the
# platform's directories, load, CPU time, the hottest thermal zone, the
# clock and pressure. A node that doesn't answer gets a row that says
# UNREACHABLE, so gaps stay visible.
#
#   sample.sh <out.csv> <interval seconds> <samples, 0 = until killed> <address>...
#
# fleet-measure.sh beside it samples a fleet from its claim directory, one
# CSV per node; this one keeps the lab's one-file layout, which the Wyse
# records since December 2026 read.
set -uo pipefail

usage="usage: sample.sh <out.csv> <interval seconds> <samples> <address>..."
out=${1:?$usage}
interval=${2:?$usage}
samples=${3:?$usage}
shift 3
[ $# -gt 0 ] || { echo "$usage" >&2; exit 2; }

HEADER="ts,node,uptime_s,memavail_kb,memfree_kb,cached_kb,swapused_kb,bun_rss_kb,sectors_w,sectors_r,root_used_mb,root_avail_mb,data_mb,logs_mb,metrics_mb,images_mb,journal_mb,load1,procs,cpu_busy_j,cpu_total_j,soc_temp_mc,cpu0_khz,mem_psi60,io_psi60"
[ -s "$out" ] || echo "$HEADER" > "$out"

# Runs on the node. The system disk is the one whole eMMC, SATA, NVMe or
# virtio disk; its sectors are summed in case there are two.
read -r -d '' REMOTE <<'EOS'
m(){ awk -v k="$1:" '$1==k{print $2}' /proc/meminfo; }
su=$(( $(m SwapTotal) - $(m SwapFree) ))
read -r _ us ni sy id io irq sirq st _ < /proc/stat
busy=$((us+ni+sy+irq+sirq+st)); tot=$((busy+id+io))
set -- $(df -B1M --output=used,avail / | tail -1)
d(){ du -sm "$1" 2>/dev/null | cut -f1; }
disk='^(mmcblk[0-9]+|sd[a-z]+|nvme[0-9]+n[0-9]+|vd[a-z]+)$'
echo "$(date -u +%FT%TZ),$(hostname -I|cut -d' ' -f1),$(cut -d' ' -f1 /proc/uptime),$(m MemAvailable),$(m MemFree),$(m Cached),$su,$(ps -o rss= -C bun|sort -n|tail -1|tr -d ' '),$(awk -v r="$disk" '$3 ~ r {s+=$10} END{print s+0}' /proc/diskstats),$(awk -v r="$disk" '$3 ~ r {s+=$6} END{print s+0}' /proc/diskstats),$1,$2,$(d /var/lib/reliaburger/data),$(d /var/lib/reliaburger/logs),$(d /var/lib/reliaburger/metrics),$(d /var/lib/reliaburger/images),$(d /var/log/journal),$(cut -d' ' -f1 /proc/loadavg),$(ps -e --no-headers|wc -l),$busy,$tot,$(cat /sys/class/thermal/thermal_zone*/temp 2>/dev/null|sort -n|tail -1),$(cat /sys/devices/system/cpu/cpu0/cpufreq/scaling_cur_freq 2>/dev/null),$(awk '/^some/{split($3,a,"=");print a[2]}' /sys/fs/cgroup/memory.pressure),$(awk '/^some/{split($3,a,"=");print a[2]}' /sys/fs/cgroup/io.pressure)"
EOS

taken=0
while :; do
    for address in "$@"; do
        # Captured first, then appended: a node that answers half a row
        # under pipefail must not leave half a row in the CSV.
        if row=$(ssh -o ConnectTimeout=5 -o BatchMode=yes -o StrictHostKeyChecking=no \
            -o UserKnownHostsFile=/dev/null -o LogLevel=ERROR "root@$address" "$REMOTE" 2>/dev/null) &&
            [ -n "$row" ]; then
            echo "$row" >> "$out"
        else
            echo "$(date -u +%FT%TZ),$address,UNREACHABLE" >> "$out"
        fi
    done
    taken=$((taken + 1))
    [ "$samples" -gt 0 ] && [ "$taken" -ge "$samples" ] && break
    sleep "$interval"
done
