#!/bin/bash
# Two appliances form a cluster from their seeds alone (x86-64, KVM): run by
# .github/workflows/appliance.yml on lab builds, whose bun is the commit's.
#
#   seeded-pair.sh <artefact dir> <version> <relish>
#
# A bridge on the runner is the LAN: dnsmasq hands each VM its reserved
# address, and the runner itself (10.42.0.1) is the operator. `relish cluster
# create --bare-metal` makes the cluster and both seeds. Node 1 reads its
# create seed from an RBSEED stick (a FAT image on a USB drive, made by
# image/lab/make-seed-stick.sh), as a real machine would; node 2 gets its
# join seed as the reliaburger.seed credential. Node 2 enrols with its token,
# fetches the master key with its new certificate, and the test passes when
# relish sees both nodes alive, node 1 says its seed came from the stick and
# was wiped from it, and no byte run of that seed is left on the stick
# (seed_wiped.py), since it carried the master key. Node 1's `runc
# --version` must then name the release mkosi.conf pins (runc_pin.py,
# #2909). Node 1's console
# dashboard must then show the cluster's verdict on tty1, and every tab when
# its key is typed on the VM's keyboard (#2150).
#
# Then the pair builds the tour's burger (examples/demo/burger) with the
# image's own Buildah, for both platforms, and pushes it into Pickle (#2144).
# Its base images are pinned on public.ecr.aws, whose anonymous quota a shared
# runner address can run out of mid-test (#3281). So the runner warms them
# first (scripts/test-images/mirror.py, with retries and Docker Hub as a
# second source) into $BASE_IMAGE_CACHE, which the workflow keeps in its
# cache, serves them on 10.42.0.1:5099, and gives each node a registries.conf
# drop-in that sends those pulls there first. Buildah checks every digest, so
# the mirror is never trusted. If the warm fails, the nodes pull from
# public.ecr.aws themselves, through the runner's NAT (dnsmasq hands out the
# runner's upstream DNS server), and a build ECR Public refuses with
# `toomanyrequests` is retried after a pause of minutes.
# Needs root (the bridge and NAT), qemu-system-x86, qemu-utils, mtools, ovmf,
# dnsmasq, iptables, python3 and /dev/kvm.
set -euo pipefail
# shellcheck source=image/tests/disk.sh
. "$(dirname "$0")/disk.sh"
out=$(cd "${1:?usage: seeded-pair.sh <artefact dir> <version> <relish>}" && pwd)
version=${2:?usage}
relish=$(readlink -f "${3:?usage}")
work=$(mktemp -d)
script_start=$(date +%s)
summary=${GITHUB_STEP_SUMMARY:-/dev/stdout}
macs=(52:54:00:42:00:01 52:54:00:42:00:02)
ips=(10.42.0.11 10.42.0.12)

sudo ip link add rbbr0 type bridge
sudo ip addr add 10.42.0.1/24 dev rbbr0
sudo ip link set rbbr0 up
# The way out, for the build's base images. Docker on the runner leaves the
# FORWARD policy at drop, so the bridge's traffic is let through by name.
nat=(POSTROUTING -s 10.42.0.0/24 ! -o rbbr0 -j MASQUERADE)
forward_out=(FORWARD -i rbbr0 -j ACCEPT)
forward_back=(FORWARD -o rbbr0 -m conntrack --ctstate RELATED,ESTABLISHED -j ACCEPT)
sudo sysctl -q -w net.ipv4.ip_forward=1
sudo iptables -t nat -A "${nat[@]}"
sudo iptables -I "${forward_out[@]}"
sudo iptables -I "${forward_back[@]}"
mirror_listen=10.42.0.1:5099
mirror_in=(INPUT -i rbbr0 -p tcp --dport "${mirror_listen##*:}" -j ACCEPT)
sudo iptables -I "${mirror_in[@]}"
dns=$(awk '/^nameserver/ { print $2; exit }' /run/systemd/resolve/resolv.conf 2>/dev/null || true)
mirror_pid=
cleanup() {
    for pid in "${pids[@]:-}"; do kill "$pid" 2>/dev/null || true; done
    [ -n "$mirror_pid" ] && kill "$mirror_pid" 2>/dev/null || true
    sudo pkill -f "dnsmasq.*rbbr0" || true
    for i in 0 1; do sudo ip link del "rbtap$i" 2>/dev/null || true; done
    sudo ip link del rbbr0 2>/dev/null || true
    sudo iptables -t nat -D "${nat[@]}" 2>/dev/null || true
    sudo iptables -D "${forward_out[@]}" 2>/dev/null || true
    sudo iptables -D "${forward_back[@]}" 2>/dev/null || true
    sudo iptables -D "${mirror_in[@]}" 2>/dev/null || true
}
trap cleanup EXIT
sudo dnsmasq --interface=rbbr0 --bind-interfaces --port=0 \
    --dhcp-range=10.42.0.100,10.42.0.200,12h --dhcp-option=3,10.42.0.1 \
    --dhcp-option=6,"${dns:-1.1.1.1}" \
    --dhcp-host="${macs[0]},${ips[0]}" --dhcp-host="${macs[1]},${ips[1]}" \
    --pid-file="$work/dnsmasq.pid" --log-facility="$work/dnsmasq.log"

export RELIABURGER_HOME="$work/home"
mkdir -p "$RELIABURGER_HOME"
# A throwaway key, so a failure can read each node's journal over SSH.
ssh-keygen -q -t ed25519 -N "" -f "$work/ssh-key"
"$relish" cluster create --bare-metal "$work/cluster" --name pair --operator 10.42.0.1 --yes \
    --network 10.42.0.0/24 --ssh-key "$work/ssh-key.pub" \
    "${macs[0]}@${ips[0]}" "${macs[1]}@${ips[1]}"

stick_name="seeds/$(echo "${macs[0]}" | tr : -).seed"
mkdir -p "$work/stick/seeds"
cp "$work/cluster/stick/$stick_name" "$work/stick/seeds/"
"$(dirname "$0")/../lab/make-seed-stick.sh" "$work/stick.img" "$work/stick"

pids=()
for i in 0 1; do
    sudo ip tuntap add "rbtap$i" mode tap user "$(id -un)"
    sudo ip link set "rbtap$i" master rbbr0 up
    zstd -q -d "$out/reliaburger-os_$version.raw.zst" -o "$work/disk$i.raw"
    disk_from_image "$work/disk$i.raw"
    cp /usr/share/OVMF/OVMF_VARS_4M.fd "$work/vars$i.fd"
    if [ "$i" = 0 ]; then
        seed_from=(-device qemu-xhci
            -drive "if=none,id=stick,format=raw,file=$work/stick.img"
            -device usb-storage,drive=stick,removable=on)
    else
        seed="$work/cluster/stick/seeds/$(echo "${macs[$i]}" | tr : -).seed"
        seed_from=(-smbios "type=11,value=io.systemd.credential.binary:reliaburger.seed=$(base64 -w0 < "$seed")")
    fi
    qemu-system-x86_64 -machine q35,accel=kvm -cpu host -smp 2 -m 2048 \
        -drive if=pflash,format=raw,readonly=on,file=/usr/share/OVMF/OVMF_CODE_4M.fd \
        -drive if=pflash,format=raw,file="$work/vars$i.fd" \
        -drive if=virtio,format=raw,file="$work/disk$i.raw" \
        -netdev "tap,id=n0,ifname=rbtap$i,script=no,downscript=no" \
        -device "virtio-net-pci,netdev=n0,mac=${macs[$i]}" \
        "${seed_from[@]}" \
        -monitor "unix:$work/monitor$i,server,nowait" \
        -display none -serial "file:$work/node$i.log" &
    pids+=($!)
done

start=$(date +%s)
result=timeout
while [ $(( $(date +%s) - start )) -lt 900 ]; do
    if grep -q "reliaburger: bun healthy" "$work/node1.log" 2>/dev/null \
        && nodes=$("$relish" nodes 2>/dev/null) \
        && [ "$(echo "$nodes" | grep -c alive)" = 2 ]; then
        result=pass
        break
    fi
    if grep -q -e "enrolling as .* failed for good" -e "reliaburger: bun not healthy" "$work"/node*.log 2>/dev/null; then
        result=fail
        break
    fi
    sleep 5
done
elapsed=$(( $(date +%s) - start ))
if [ "$result" = pass ]; then
    for line in "reliaburger: seed from the RBSEED stick ($stick_name)" \
        "reliaburger: wiped $stick_name from the RBSEED stick: it held the master key"; do
        if ! grep -qF "$line" "$work/node0.log"; then
            echo "node 1 never said: $line"
            result=fail
        fi
    done
    if [ "$result" = pass ] \
        && ! python3 "$(dirname "$0")/seed_wiped.py" "$work/stick.img" "$work/cluster/stick/$stick_name"; then
        result=fail
    fi
fi
# The runc on node 1's PATH is the one the image built from its pin (#2909),
# not Ubuntu's.
runc=skipped
if [ "$result" = pass ]; then
    runc=fail
    if timeout 30 ssh -i "$work/ssh-key" -o StrictHostKeyChecking=no \
            -o UserKnownHostsFile=/dev/null -o ConnectTimeout=10 -o LogLevel=ERROR \
            "root@${ips[0]}" runc --version >"$work/runc-version" 2>&1 \
        && python3 "$(dirname "$0")/runc_pin.py" installed "$(dirname "$0")/.." "$work/runc-version"; then
        runc=pass
    else
        cat "$work/runc-version" 2>/dev/null || true
        result=fail
    fi
fi
# The console dashboard on node 1's tty1 (#2150). The cluster's verdict is
# what bun answers the console as its read-only principal, through the
# node's TLS, so the line shows the console reaches its own bun. /dev/vcs1
# is the text on tty1: no framebuffer capture needed.
dashboard=skipped
if [ "$result" = pass ]; then
    dashboard=fail
    dashboard_deadline=$(($(date +%s) + 90))
    while [ "$(date +%s)" -lt "$dashboard_deadline" ]; do
        if timeout 30 ssh -i "$work/ssh-key" -o StrictHostKeyChecking=no \
                -o UserKnownHostsFile=/dev/null -o ConnectTimeout=10 -o LogLevel=ERROR \
                "root@${ips[0]}" cat /dev/vcs1 >"$work/screen.txt" 2>/dev/null \
            && tr -s ' ' <"$work/screen.txt" | grep -qE "Cluster (HEALTHY|DEGRADED|DOWN)"; then
            dashboard=pass
            break
        fi
        sleep 5
    done
    # Then its keys: each tab's number and the right arrow, typed on the
    # VM's keyboard through QEMU's monitor, as at the machine itself, and
    # each tab read back from tty1 (console_tabs.py).
    if [ "$dashboard" = pass ] && ! python3 "$(dirname "$0")/console_tabs.py" "$work/monitor0" \
            --expect 2=CPU --expect 4=Raft --expect "4=updates in" --expect 5=Kernel --expect 5=runc -- \
            timeout 30 ssh -i "$work/ssh-key" -o StrictHostKeyChecking=no \
            -o UserKnownHostsFile=/dev/null -o ConnectTimeout=10 -o LogLevel=ERROR \
            "root@${ips[0]}" cat /dev/vcs1; then
        dashboard=fail
    fi
    if [ "$dashboard" != pass ]; then
        echo "--- tty1 of node 1 ---"
        fold -w 80 "$work/screen.txt" 2>/dev/null | grep -v '^ *$' || true
        echo "--- node 1 console journal ---"
        timeout 30 ssh -i "$work/ssh-key" -o StrictHostKeyChecking=no \
            -o UserKnownHostsFile=/dev/null -o ConnectTimeout=10 -o LogLevel=ERROR \
            "root@${ips[0]}" journalctl -b --no-pager -u reliaburger-console.service \
            2>&1 | tail -n 60 || true
        result=fail
    fi
fi
# The tour's first step, on the appliances' own Buildah, with its base
# images from the runner's mirror (#3281).
build=skipped
build_elapsed=0
mirror=skipped
if [ "$result" = pass ]; then
    build_start=$(date +%s)
    burger="$(dirname "$0")/../../examples/demo/burger/burger.toml"
    dockerfile="$(dirname "$0")/../../examples/demo/burger/Dockerfile"
    mirror_py="$(dirname "$0")/../../scripts/test-images/mirror.py"
    base_images=${BASE_IMAGE_CACHE:-$work/base-images}
    mirror=fail
    if python3 "$mirror_py" warm --cache "$base_images" --dockerfile "$dockerfile" \
            --arch amd64 --arch arm64; then
        python3 "$mirror_py" serve --cache "$base_images" --listen "$mirror_listen" \
            >"$work/mirror.log" 2>&1 &
        mirror_pid=$!
        python3 "$mirror_py" registries-conf --dockerfile "$dockerfile" --listen "$mirror_listen" \
            >"$work/mirror.conf"
        mirror=pass
        for ip in "${ips[@]}"; do
            if ! timeout 30 ssh -i "$work/ssh-key" -o StrictHostKeyChecking=no \
                    -o UserKnownHostsFile=/dev/null -o ConnectTimeout=10 -o LogLevel=ERROR \
                    "root@$ip" 'mkdir -p /etc/containers/registries.conf.d &&
                        cat > /etc/containers/registries.conf.d/50-seeded-pair-mirror.conf' \
                    <"$work/mirror.conf"; then
                echo "warning: couldn't give $ip the mirror; it pulls from the registry itself"
                mirror=fail
            fi
        done
    else
        echo "warning: warming the burger's base images failed; the nodes pull them themselves"
    fi
    # The second line: ECR Public's refusals last minutes, and Buildah's own
    # retries wait seconds. Retry only that refusal, and only while the
    # step's 40 minutes leave room for another build.
    attempt=1
    while :; do
        if "$relish" build "$burger" 2>&1 | tee "$work/build.log"; then
            build=pass
            break
        fi
        build=fail
        if [ "$attempt" -ge 3 ] || ! grep -q toomanyrequests "$work/build.log" \
                || [ $(( $(date +%s) - script_start )) -gt 1500 ]; then
            result=fail
            break
        fi
        echo "the registry refused a base image (toomanyrequests); building again in $((attempt * 120)) s"
        sleep $((attempt * 120))
        attempt=$((attempt + 1))
    done
    build_elapsed=$(( $(date +%s) - build_start ))
fi
for i in 0 1; do
    echo "--- node $((i + 1)) console ---"
    cat "$work/node$i.log" || true
done
if [ "$result" != pass ]; then
    # The cluster's own view, from node 1, which answers when node 2 won't.
    for command in nodes council events; do
        echo "--- relish $command ---"
        "$relish" "$command" 2>&1 || true
    done
    for i in 0 1; do
        echo "--- node $((i + 1)) bun journal ---"
        timeout 30 ssh -i "$work/ssh-key" -o StrictHostKeyChecking=no \
            -o UserKnownHostsFile=/dev/null -o ConnectTimeout=10 "root@${ips[$i]}" \
            journalctl -b -o short-monotonic --no-pager -u reliaburger.service 2>&1 \
            | grep -v "snapshot collection failed" | tail -n 150 || true
    done
fi
{
    echo "### Seeded pair: $result after ${elapsed} s"
    echo "Console dashboard shows the cluster and every tab: $dashboard"
    echo "Node 1's runc is the pinned build: $runc"
    echo "Burger built on the pair: $build after ${build_elapsed} s"
    served=$(grep -ac '"GET /v2/.* 200 ' "$work/mirror.log" 2>/dev/null || true)
    echo "Its base images from the runner's mirror: $mirror (${served:-0} pulls answered)"
    echo '```'
    "$relish" nodes 2>&1 || true
    tail -n 20 "$work/build.log" 2>/dev/null || true
    grep -a -h "reliaburger:" "$work"/node*.log | grep -v "reliaburger: journal:" || true
    echo '```'
} >> "$summary"
[ "$result" = pass ]
