#!/bin/bash
# Three appliances hand a failover ingress address between them (x86-64,
# KVM): the plan's QEMU appliance lane for #2109
# (docs/plans/2026-12-06-plan-failover-ingress-address.md, "The appliance").
# Run by .github/workflows/appliance.yml on lab builds, whose bun is the
# commit's.
#
#   failover-trio.sh <artefact dir> <version> <relish>
#
# The bridge LAN of seeded-pair.sh, with three machines seeded by credential
# and the runner (10.42.0.1) as the operator. dnsmasq's pool starts at .100,
# so the failover address, 10.42.0.50, is outside it, as the manual asks.
# Once all three nodes are alive the test declares [address.front] and the
# runner asks http://10.42.0.50/ for an answer five times a second
# (failover_gaps.py probe): any status counts, since only the holder's
# Wrapper answers there. Then:
#
#   1. `relish addresses move front`: a graceful handover, which must leave
#      no gap over HANDOVER_BUDGET seconds;
#   2. the holder's QEMU is killed with SIGKILL, the hypervisor's power cut:
#      the next node must answer within CRASH_BUDGET seconds (the exit
#      test's 15 s, maintainer decision of 9 December 2026);
#   3. the killed machine boots again and rejoins, and the address must stay
#      where it is for STICKY_SECONDS.
#
# Each step must end with exactly one holder, another than before. What it
# catches that the namespace test can't: the real image's networkd, its
# capabilities, and the kernel's lifetime on a slow machine.
# Needs root (the bridge), qemu-system-x86, ovmf, dnsmasq and /dev/kvm.
set -euo pipefail
# shellcheck source=image/tests/disk.sh
. "$(dirname "$0")/disk.sh"
out=$(cd "${1:?usage: failover-trio.sh <artefact dir> <version> <relish>}" && pwd)
version=${2:?usage}
relish=$(readlink -f "${3:?usage}")
here=$(cd "$(dirname "$0")" && pwd)
work=$(mktemp -d)
summary=${GITHUB_STEP_SUMMARY:-/dev/stdout}
macs=(52:54:00:42:00:01 52:54:00:42:00:02 52:54:00:42:00:03)
ips=(10.42.0.11 10.42.0.12 10.42.0.13)
address=10.42.0.50
HANDOVER_BUDGET=${HANDOVER_BUDGET:-10}
CRASH_BUDGET=${CRASH_BUDGET:-15}
STICKY_SECONDS=${STICKY_SECONDS:-60}

sudo ip link add rbbr0 type bridge
sudo ip addr add 10.42.0.1/24 dev rbbr0
sudo ip link set rbbr0 up
pids=()
prober=
result=fail
steps=()
finished=false
failed_at=
# A command that fails under `set -e` (a refused `relish apply` or `move`)
# ends the script: the EXIT trap still writes the diagnostics and the step
# summary, naming the command (report, below).
trap 'failed_at=$BASH_COMMAND' ERR
cleanup() {
    report || true
    [ -n "$prober" ] && kill "$prober" 2>/dev/null || true
    for pid in "${pids[@]:-}"; do kill "$pid" 2>/dev/null || true; done
    sudo pkill -f "dnsmasq.*rbbr0" || true
    for i in 0 1 2; do sudo ip link del "rbtap$i" 2>/dev/null || true; done
    sudo ip link del rbbr0 2>/dev/null || true
}
trap cleanup EXIT

report() {
    if [ "$finished" != true ]; then
        result=fail
        steps+=("stopped early: ${failed_at:-an unexpected exit}")
    fi
    if [ "$result" != pass ]; then
        for command in nodes addresses council events; do
            echo "--- relish $command ---"
            "$relish" "$command" 2>&1 || true
        done
        for i in 0 1 2; do
            echo "--- node $((i + 1)) bun journal ---"
            timeout 30 ssh -i "$work/ssh-key" -o StrictHostKeyChecking=no \
                -o UserKnownHostsFile=/dev/null -o ConnectTimeout=10 "root@${ips[$i]}" \
                journalctl -b -o short-monotonic --no-pager -u reliaburger.service 2>&1 \
                | grep -e addresses -e wrapper | tail -n 80 || true
        done
        tail -n 40 "$work/probe.log" 2>/dev/null || true
    fi
    {
        echo "### Failover trio: $result"
        for step in "${steps[@]}"; do echo "- $step"; done
        echo '```'
        "$relish" addresses 2>&1 || true
        echo '```'
    } >> "$summary"
}
sudo dnsmasq --interface=rbbr0 --bind-interfaces --port=0 \
    --dhcp-range=10.42.0.100,10.42.0.200,12h --dhcp-option=3,10.42.0.1 \
    --dhcp-host="${macs[0]},${ips[0]}" --dhcp-host="${macs[1]},${ips[1]}" \
    --dhcp-host="${macs[2]},${ips[2]}" \
    --pid-file="$work/dnsmasq.pid" --log-facility="$work/dnsmasq.log"

export RELIABURGER_HOME="$work/home"
mkdir -p "$RELIABURGER_HOME"
ssh-keygen -q -t ed25519 -N "" -f "$work/ssh-key"
"$relish" cluster create --bare-metal "$work/cluster" --name trio --operator 10.42.0.1 --yes \
    --network 10.42.0.0/24 --ssh-key "$work/ssh-key.pub" \
    "${macs[0]}@${ips[0]}" "${macs[1]}@${ips[1]}" "${macs[2]}@${ips[2]}"

# boot I: start machine I (0-based) from its disk, made on its first boot.
boot() {
    local i=$1 seed
    if [ ! -e "$work/disk$i.raw" ]; then
        sudo ip tuntap add "rbtap$i" mode tap user "$(id -un)"
        sudo ip link set "rbtap$i" master rbbr0 up
        zstd -q -d "$out/reliaburger-os_$version.raw.zst" -o "$work/disk$i.raw"
        disk_from_image "$work/disk$i.raw"
        cp /usr/share/OVMF/OVMF_VARS_4M.fd "$work/vars$i.fd"
    fi
    seed="$work/cluster/stick/seeds/$(echo "${macs[$i]}" | tr : -).seed"
    qemu-system-x86_64 -machine q35,accel=kvm -cpu host -smp 2 -m 2048 \
        -drive if=pflash,format=raw,readonly=on,file=/usr/share/OVMF/OVMF_CODE_4M.fd \
        -drive if=pflash,format=raw,file="$work/vars$i.fd" \
        -drive if=virtio,format=raw,file="$work/disk$i.raw" \
        -netdev "tap,id=n0,ifname=rbtap$i,script=no,downscript=no" \
        -device "virtio-net-pci,netdev=n0,mac=${macs[$i]}" \
        -smbios "type=11,value=io.systemd.credential.binary:reliaburger.seed=$(base64 -w0 < "$seed")" \
        -display none -serial "file:$work/node$i.log" &
    pids[i]=$!
}

# alive: how many nodes relish sees alive.
alive() { "$relish" nodes 2>/dev/null | grep -c alive || true; }

# holder: the node holding front now, or nothing.
holder() {
    "$relish" addresses -o json > "$work/addresses.json" 2>/dev/null || return 0
    python3 "$here/failover_gaps.py" holder "$work/addresses.json" front || true
}

# wait_for_holder OTHER_THAN SECONDS: wait for a holder that isn't
# OTHER_THAN, and print it.
wait_for_holder() {
    local not=$1 deadline=$(( $(date +%s) + $2 )) now
    while [ "$(date +%s)" -lt "$deadline" ]; do
        now=$(holder)
        if [ -n "$now" ] && [ "$now" != "$not" ]; then
            echo "$now"
            return 0
        fi
        sleep 1
    done
    return 1
}

now_ms() { date +%s%3N; }

for i in 0 1 2; do boot "$i"; done

result=pass
start=$(date +%s)
while [ "$(alive)" != 3 ]; do
    if [ $(( $(date +%s) - start )) -gt 900 ]; then
        steps+=("three nodes alive: timeout")
        result=fail
        break
    fi
    sleep 5
done

if [ "$result" = pass ]; then
    cat > "$work/address.toml" <<TOML
[address.front]
network = "$address/24"
serves = "ingress"
TOML
    "$relish" apply -f "$work/address.toml"
    if first=$(wait_for_holder "" 60); then
        steps+=("declared: $first holds $address")
    else
        steps+=("declared: nobody took $address within 60 s")
        result=fail
    fi
fi

if [ "$result" = pass ]; then
    python3 "$here/failover_gaps.py" probe "http://$address/" "$work/probe.log" &
    prober=$!
    sleep 5

    # 1. A graceful handover.
    since=$(now_ms)
    "$relish" addresses move front
    if second=$(wait_for_holder "$first" 60) && sleep 3 \
        && gap=$(python3 "$here/failover_gaps.py" gap "$work/probe.log" "$since" "$HANDOVER_BUDGET"); then
        steps+=("move: $first to $second, $gap")
    else
        steps+=("move from $first: ${second:-no new holder}, ${gap:-over budget}")
        result=fail
    fi
fi

if [ "$result" = pass ]; then
    # 2. The holder loses its power: its QEMU is killed.
    victim=$(( ${second##*-} - 1 ))
    since=$(now_ms)
    kill -9 "${pids[$victim]}"
    if third=$(wait_for_holder "$second" 60) && sleep 3 \
        && gap=$(python3 "$here/failover_gaps.py" gap "$work/probe.log" "$since" "$CRASH_BUDGET"); then
        steps+=("power cut on $second: $third took over, $gap")
    else
        steps+=("power cut on $second: ${third:-no new holder}, ${gap:-over budget}")
        result=fail
    fi
fi

if [ "$result" = pass ]; then
    # 3. The machine comes back, and the address stays put.
    boot "$victim"
    deadline=$(( $(date +%s) + 600 ))
    while [ "$(alive)" != 3 ] && [ "$(date +%s)" -lt "$deadline" ]; do sleep 5; done
    if [ "$(alive)" != 3 ]; then
        steps+=("$second never came back")
        result=fail
    else
        moved=
        deadline=$(( $(date +%s) + STICKY_SECONDS ))
        while [ "$(date +%s)" -lt "$deadline" ]; do
            now=$(holder)
            if [ "$now" != "$third" ]; then moved=${now:-nobody}; break; fi
            sleep 2
        done
        if [ -n "$moved" ]; then
            steps+=("$second came back and the address moved to $moved")
            result=fail
        else
            steps+=("$second came back; $third kept the address for $STICKY_SECONDS s")
        fi
    fi
fi

finished=true
[ "$result" = pass ]
