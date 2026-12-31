#!/usr/bin/env bash
# The Reliaburger Linux lab for the agent comparison (#1679, design 2).
#
# Three Lima VMs (gymrb-1, -2, -3) from the k3s lab's own template
# (../k8s/lima.yaml: Ubuntu 24.04, 2 CPUs, 3 GiB, user-v2), so both platforms
# run in identical machines. Each reset builds a fresh runc cluster on them
# with `relish setup --ssh`, as an operator would and as
# scripts/release/qualify-ssh-setup.sh does, then opens the workload fault
# policy (`[testing]`: inject_workload_faults, nothing on nodes). The gym
# reaches node 1's API at https://127.0.0.1:17117, the one port the lab
# forwards, with the CA and admin token setup made. Node names are node-1 to
# node-3, setup's names for machines it reaches over SSH.
#
# GYM_INSTANCE (1 to 9) gives several passes a lab each on one host, as on
# the k3s lab: instance N runs gymrb-N-1 to -3, forwards its API to
# 17117 + N - 1, tunnels setup through ports 26100 + 10 * (N - 1) and on,
# and keeps its state in $GYM_RB_HOME/instance-N. GYM_RB_LAB_PREFIX renames
# the VMs. scripts/gym/instance.py derives the same names.
#
#   lab.sh tools              download and check the published relish for this
#                             host ($RELIABURGER_VERSION in ../k8s/versions.env)
#   lab.sh create             create and start the three VMs, and install the
#                             packages a node needs, so no reset waits on apt
#   lab.sh reset --nodes N    a fresh cluster on the first N VMs (1 to 3): what
#                             the gym runs before every run
#   lab.sh status             the VMs, Bun on each, and the cluster's council
#   lab.sh versions           what the lab runs, for the record
#   lab.sh delete             delete the three VMs and the instance's state
#
# setup installs the published release matching the relish it runs, which
# lab.sh tools fetched (GYM_RB_RELISH picks another relish). With
# GYM_RB_LINUX_BINARIES=DIR it installs DIR/bun and DIR/relish instead
# (`setup --development-binaries`), for a build that has no release.
#
# GYM_LAB_DRY_RUN=1 prints each command instead of running it, which is how
# the portable tests check the steps without a VM. Nothing here touches a VM
# whose name doesn't start with the prefix and a dash.
set -euo pipefail

here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
k8s=$(cd "$here/../k8s" && pwd)
# The pins both labs share: the Reliaburger release and Lima.
# shellcheck source=/dev/null
. "$k8s/versions.env"
# A benchmark names the release it runs (slow_load_bench.py).
RELIABURGER_VERSION=${GYM_RELIABURGER_VERSION:-$RELIABURGER_VERSION}

GYM_RB_HOME=${GYM_RB_HOME:-$HOME/github/rb-wt/gym-rb}
LIMACTL=${GYM_LIMACTL:-limactl}
DRY_RUN=${GYM_LAB_DRY_RUN:-}
INSTANCE=${GYM_INSTANCE:-1}
case "$INSTANCE" in
    [1-9]) ;;
    *) echo "lab: refusing GYM_INSTANCE=$INSTANCE: use a number from 1 to 9" >&2; exit 1 ;;
esac
if [ "$INSTANCE" = 1 ]; then
    PREFIX=${GYM_RB_LAB_PREFIX:-gymrb}
else
    PREFIX=${GYM_RB_LAB_PREFIX:-gymrb-$INSTANCE}
fi
# A plain lowercase name, so it can't smuggle a shell word into a command or
# name the shared reliaburger-* development VMs. It's the cluster's name too,
# which setup limits to 32 characters.
case "$PREFIX" in
    *[![:lower:][:digit:]-]*|reliaburger*|[![:lower:]]*) echo "lab: refusing GYM_RB_LAB_PREFIX=$PREFIX: use lowercase letters, digits and dashes, starting with a letter" >&2; exit 1 ;;
esac
[ "${#PREFIX}" -le 24 ] || { echo "lab: refusing GYM_RB_LAB_PREFIX=$PREFIX: 24 characters at most" >&2; exit 1; }
VMS=("$PREFIX-1" "$PREFIX-2" "$PREFIX-3")
API_PORT=$((17117 + INSTANCE - 1))
# setup tunnels each machine's API through SETUP_PORT + index while it runs,
# and the first machine's ingress through SETUP_PORT + 8.
SETUP_PORT=$((26100 + (INSTANCE - 1) * 10))
STATE=$GYM_RB_HOME/instance-$INSTANCE
HOME_DIR=$STATE/home
RELISH=${GYM_RB_RELISH:-$GYM_RB_HOME/bin/relish}
LINUX_BINARIES=${GYM_RB_LINUX_BINARIES:-}
# gym-shop's archive (../k8s/versions.env), pushed into Pickle at every reset
# when it's there, through node 1's loopback registry listener.
SHOP_TAR=${GYM_SHOP_IMAGE_TAR:-$HOME/github/rb-wt/gym-shop/gym-shop.tar}
PICKLE_PORT=5050
# What a node needs from the distribution (src/relish/quickstart/server.rs,
# PACKAGES), installed once at create so a reset never waits on apt.
PACKAGES="runc uidmap iptables iproute2 btrfs-progs nftables curl"
# The fault policy every lab node serves: workload faults only, for people
# and for an agent token with the fault grant (#2845). No node operations,
# so the policy matches the k3s side's namespace opt-in.
TESTING_POLICY='[testing]
safety_class = "development"
allowed_operations = ["inject_workload_faults", "inject_agent_workload_faults"]'

say() { echo "lab: $*" >&2; }
die() { echo "lab: $*" >&2; exit 1; }

run() {
    if [ -n "$DRY_RUN" ]; then
        printf '+ %s\n' "$*"
        return 0
    fi
    "$@"
}

capture() {
    local placeholder=$1; shift
    if [ -n "$DRY_RUN" ]; then
        printf '+ %s\n' "$*" >&2
        echo "$placeholder"
        return 0
    fi
    "$@"
}

check_vm() {
    case "$1" in "$PREFIX"-[123]) ;; *) die "refusing to touch VM $1" ;; esac
}

on() {
    local vm=$1; shift
    check_vm "$vm"
    run "$LIMACTL" shell "$vm" sudo sh -c "$*"
}

host_asset() {
    local os arch
    case "$(uname -s)" in
        Darwin) os=macos ;;
        Linux) os=linux ;;
        *) die "unsupported host $(uname -s)" ;;
    esac
    case "$(uname -m)" in
        arm64|aarch64) arch=aarch64 ;;
        x86_64|amd64) arch=x86_64 ;;
        *) die "unsupported architecture $(uname -m)" ;;
    esac
    echo "relish-$os-$arch"
}

command_tools() {
    local asset url sums want got
    asset=$(host_asset)
    url="https://github.com/reliaburger/reliaburger/releases/download/v$RELIABURGER_VERSION"
    run mkdir -p "$GYM_RB_HOME/bin" "$GYM_RB_HOME/downloads"
    sums=$GYM_RB_HOME/downloads/SHA256SUMS-$RELIABURGER_VERSION
    run curl -fsSL --retry 3 -o "$sums" "$url/SHA256SUMS"
    run curl -fsSL --retry 3 -o "$GYM_RB_HOME/bin/relish.part" "$url/$asset"
    if [ -z "$DRY_RUN" ]; then
        want=$(awk -v n="$asset" '$2 == n || $2 == "*"n { print $1 }' "$sums")
        got=$(shasum -a 256 "$GYM_RB_HOME/bin/relish.part" | awk '{print $1}')
        [ -n "$want" ] || die "SHA256SUMS lists no $asset"
        [ "$want" = "$got" ] || die "$asset: sha256 $got, expected $want"
    else
        printf '+ check %s against %s\n' "$asset" "$sums"
    fi
    run chmod 0755 "$GYM_RB_HOME/bin/relish.part"
    run mv "$GYM_RB_HOME/bin/relish.part" "$GYM_RB_HOME/bin/relish"
    say "relish $RELIABURGER_VERSION in $GYM_RB_HOME/bin"
}

# The operator's ssh for setup: Lima's key, and no host-key prompts for VMs
# made a minute ago (qualify-ssh-setup.sh's wrapper).
write_ssh_wrapper() {
    local identity=${LIMA_HOME:-$HOME/.lima}/_config/user
    run mkdir -p "$STATE/bin" "$HOME_DIR"
    if [ -n "$DRY_RUN" ]; then
        printf '+ write %s/bin/ssh with %s\n' "$STATE" "$identity"
        return 0
    fi
    cat >"$STATE/bin/ssh" <<EOF
#!/bin/sh
exec /usr/bin/ssh -i "$identity" -o IdentitiesOnly=yes \\
    -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o LogLevel=ERROR "\$@"
EOF
    chmod 0755 "$STATE/bin/ssh"
}

command_create() {
    command -v "$LIMACTL" >/dev/null || [ -n "$DRY_RUN" ] || die "limactl isn't installed"
    local vm
    for vm in "${VMS[@]}"; do
        check_vm "$vm"
        if [ "$vm" = "${VMS[0]}" ]; then
            run "$LIMACTL" create --name "$vm" --tty=false \
                --set ".portForwards = [{\"guestPort\": 9117, \"hostIP\": \"127.0.0.1\", \"hostPort\": $API_PORT}] + .portForwards" \
                "$k8s/lima.yaml"
        else
            run "$LIMACTL" create --name "$vm" --tty=false "$k8s/lima.yaml"
        fi
    done
    for vm in "${VMS[@]}"; do run "$LIMACTL" start --tty=false --timeout 20m "$vm"; done
    for vm in "${VMS[@]}"; do
        # Unattended upgrades take dpkg's lock at random, and setup's own
        # package check then fails a reset (seen 9 December 2026).
        on "$vm" "systemctl disable --now unattended-upgrades.service apt-daily.timer apt-daily-upgrade.timer >/dev/null 2>&1; \
            export DEBIAN_FRONTEND=noninteractive; apt-get update -qq && apt-get install -y -qq $PACKAGES >/dev/null"
    done
    write_ssh_wrapper
    say "created ${VMS[*]}; reset builds a cluster, whose API is then at https://127.0.0.1:$API_PORT"
}

ssh_port_of() {
    capture "<ssh port of $1>" "$LIMACTL" list --format '{{.SSHLocalPort}}' "$1"
}

address_of() {
    capture "<address of $1>" "$LIMACTL" shell "$1" sh -c \
        "ip -4 -o addr show scope global | awk 'NR == 1 { split(\$4, a, \"/\"); print a[1] }'"
}

# relish as the operator who ran setup: this instance's home and ssh.
operator() {
    run env PATH="$STATE/bin:$PATH" RELIABURGER_HOME="$HOME_DIR" "$RELISH" "$@"
}

# relish as the lab's admin through the forwarded port, with what setup saved.
admin() {
    if [ -n "$DRY_RUN" ]; then
        printf '+ %s %s (as admin on https://127.0.0.1:%s)\n' "$RELISH" "$*" "$API_PORT"
        return 0
    fi
    [ -s "$STATE/lab.env" ] || die "no cluster: run lab.sh reset first"
    # shellcheck source=/dev/null
    (set -a; . "$STATE/lab.env"; "$RELISH" "$@")
}

# The endpoint, CA and admin token the gym uses, from setup's saved context.
# The context names node 1 by its SSH address (127.0.0.1:9117), which isn't
# the port this lab forwards.
write_lab_env() {
    if [ -n "$DRY_RUN" ]; then
        printf '+ write %s/lab.env from %s/context.json\n' "$STATE" "$HOME_DIR"
        return 0
    fi
    python3 - "$HOME_DIR/context.json" "$API_PORT" >"$STATE/lab.env" <<'EOF'
import json, shlex, sys
context = json.load(open(sys.argv[1]))
print(f"RELIABURGER_ENDPOINT=https://127.0.0.1:{sys.argv[2]}")
print(f"RELIABURGER_CA_CERT={shlex.quote(str(context['ca_cert']))}")
print(f"RELIABURGER_TOKEN={shlex.quote(context['token'].strip())}")
EOF
    chmod 0600 "$STATE/lab.env"
}

# Replace a node's [testing] table (setup writes the protected default) with
# the lab's policy, and label the node `gym_node = "gym-N"`, the name the
# k3s lab's node has, so a manifest can pin an app to the same machine on
# both labs (`placement.required = ["gym_node=gym-2"]` and the k3s port's
# `kubernetes.io/hostname: gym-2`). Bun reads both at start.
open_fault_policy() {
    on "$1" "f=/etc/reliaburger/node.toml; \
        awk '/^\\[/ { skip = (\$0 ~ /^\\[testing[].]/) } !skip' \$f | \
        awk '!/^gym_node = / { print } /^\\[node[.]labels\\]\$/ { print \"gym_node = \\\"$2\\\"\" }' > \$f.gym && \
        printf '\\n%s\\n' '$TESTING_POLICY' >> \$f.gym && cat \$f.gym > \$f && rm -f \$f.gym && \
        { systemctl restart reliaburger.service || { sleep 3; systemctl restart reliaburger.service; }; }"
}

wait_for_council() {
    local nodes=$1 voters
    voters=$(( nodes % 2 == 1 ? nodes : nodes - 1 ))
    if [ -n "$DRY_RUN" ]; then
        printf '+ wait for %s/%s voters on https://127.0.0.1:%s\n' "$voters" "$voters" "$API_PORT"
        return 0
    fi
    for _ in $(seq 120); do
        if admin council status -o json 2>/dev/null | python3 -c '
import json, sys
summary = json.load(sys.stdin).get("summary") or {}
sys.exit(0 if len(summary.get("leaders") or []) == 1
         and len(summary.get("voters_answering") or []) >= int(sys.argv[1]) else 1)' "$voters" 2>/dev/null
        then
            return 0
        fi
        sleep 2
    done
    die "the council didn't come back on https://127.0.0.1:$API_PORT within four minutes"
}

command_reset_nodes() {
    local nodes=$1 i vm targets=() addresses=() all=() started
    case "$nodes" in 1|2|3) ;; *) die "--nodes must be 1, 2 or 3" ;; esac
    [ -x "$RELISH" ] || [ -n "$DRY_RUN" ] || die "no relish at $RELISH: run lab.sh tools first"
    started=$(date +%s)
    write_ssh_wrapper
    for vm in "${VMS[@]}"; do
        check_vm "$vm"
        all+=("$USER@127.0.0.1:$(ssh_port_of "$vm")")
    done
    # The last reset's machines, which setup checks against what it built
    # there: a three-node cluster leaves nodes 2 and 3 behind when the next
    # run wants one, and each reset removes only its own. With no record (a
    # new lab), every machine, each of which is then already clean.
    local previous=3
    if [ -s "$STATE/nodes" ]; then previous=$(cat "$STATE/nodes"); fi
    case "$previous" in 1|2|3) ;; *) previous=3 ;; esac
    operator setup --ssh "$(IFS=,; echo "${all[*]:0:$previous}")" --name "$PREFIX" --remove --yes
    run rm -f "$STATE/lab.env" "$STATE/nodes"
    for ((i = 0; i < nodes; i++)); do
        targets+=("${all[$i]}")
        addresses+=("$(address_of "${VMS[$i]}")")
    done
    # Recorded before setup starts, so a setup that fails half way is still
    # removed from the right machines next time.
    if [ -n "$DRY_RUN" ]; then
        printf '+ record %s node(s) in %s/nodes\n' "$nodes" "$STATE"
    else
        echo "$nodes" >"$STATE/nodes"
    fi
    local development=()
    [ -z "$LINUX_BINARIES" ] || development=(--development-binaries "$LINUX_BINARIES")
    operator setup --ssh "$(IFS=,; echo "${targets[*]}")" \
        --advertise "$(IFS=,; echo "${addresses[*]}")" --name "$PREFIX" \
        --api-port "$SETUP_PORT" --ingress-port "$((SETUP_PORT + 8))" \
        ${development[@]+"${development[@]}"}
    write_lab_env
    for ((i = 0; i < nodes; i++)); do open_fault_policy "${VMS[$i]}" "gym-$((i + 1))"; done
    wait_for_council "$nodes"
    # setup proves the cluster with a hello app; a run starts from nothing.
    # The council that just came back may still be settling its leader
    # (a 503 says retry), so try for a minute.
    if [ -n "$DRY_RUN" ]; then
        admin delete hello
    else
        local tries
        for tries in $(seq 20); do
            admin delete hello && break
            [ "$tries" -lt 20 ] || die "couldn't delete setup's hello app"
            sleep 3
        done
    fi
    push_shop_image
    if [ -z "$DRY_RUN" ]; then
        say "reliaburger $RELIABURGER_VERSION on $nodes node(s) in $(( $(date +%s) - started )) s; API at https://127.0.0.1:$API_PORT"
    fi
}
PUSH_IMAGE=$here/push_image.py

# Refuse a gym-shop archive that isn't the pinned build (versions.env).
check_shop_digest() {
    local got
    if [ -n "$DRY_RUN" ]; then
        printf '+ check %s is %s\n' "$SHOP_TAR" "$GYM_SHOP_IMAGE_DIGEST"
        return 0
    fi
    got=$(python3 "$PUSH_IMAGE" --digest "$SHOP_TAR" linux/arm64)
    [ "$got" = "$GYM_SHOP_IMAGE_DIGEST" ] || die "$SHOP_TAR holds $got, not the pinned $GYM_SHOP_IMAGE_DIGEST"
}

# Push gym-shop into the new cluster's registry from node 1, as admin, with
# push_image.py (the node has python3 and no registry client). Apps then name
# it by its bare name, which Pickle binds to the pushed digest.
push_shop_image() {
    local vm=${VMS[0]} token
    if [ ! -s "$SHOP_TAR" ] && [ -z "$DRY_RUN" ]; then
        say "no gym-shop archive at $SHOP_TAR: the shop scenarios can't run on this cluster"
        return 0
    fi
    check_shop_digest
    run "$LIMACTL" copy "$SHOP_TAR" "$vm:/tmp/gym-shop.tar"
    run "$LIMACTL" copy "$here/push_image.py" "$vm:/tmp/push_image.py"
    if [ -n "$DRY_RUN" ]; then
        token='<admin token>'
    else
        # shellcheck source=/dev/null
        token=$(set -a; . "$STATE/lab.env"; printf '%s' "$RELIABURGER_TOKEN")
    fi
    # The registry serves the node's certificate: check its chain against
    # the node's own copies of the cluster's CAs.
    on "$vm" "cat /etc/reliaburger/identity/root-ca.crt /etc/reliaburger/identity/node-ca.crt \
        > /tmp/gym-ca.pem && REGISTRY_TOKEN='$token' python3 /tmp/push_image.py \
        --ca-cert /tmp/gym-ca.pem /tmp/gym-shop.tar https://127.0.0.1:$PICKLE_PORT $GYM_SHOP_IMAGE \
        && rm -f /tmp/gym-shop.tar /tmp/push_image.py /tmp/gym-ca.pem"
}

command_status() {
    local vm state bun
    for vm in "${VMS[@]}"; do
        state=$(capture "<status of $vm>" "$LIMACTL" list --format '{{.Status}}' "$vm" 2>/dev/null || true)
        [ -n "$state" ] || state=absent
        bun=-
        if [ "$state" = Running ] || [ -n "$DRY_RUN" ]; then
            bun=$(capture "<bun on $vm>" "$LIMACTL" shell "$vm" systemctl is-active reliaburger.service 2>/dev/null || true)
        fi
        echo "$vm: $state; bun: ${bun:-inactive}"
    done
    if [ -s "$STATE/lab.env" ] || [ -n "$DRY_RUN" ]; then
        echo "api: https://127.0.0.1:$API_PORT"
        admin council status || echo "council: no answer"
    else
        echo "api: no cluster (run lab.sh reset --nodes N)"
    fi
}

command_versions() {
    echo "reliaburger: $RELIABURGER_VERSION"
    echo "relish (setup): $(capture "<relish --version>" "$RELISH" --version 2>/dev/null || echo missing)"
    if [ -n "$LINUX_BINARIES" ]; then
        echo "node binaries: development, $LINUX_BINARIES"
    else
        echo "node binaries: the published release"
    fi
    echo "lima: $(capture "<limactl --version>" "$LIMACTL" --version)"
    echo "image: $GYM_IMAGE"
}

command_delete() {
    local vm
    for vm in "${VMS[@]}"; do
        check_vm "$vm"
        run "$LIMACTL" delete --force "$vm" || true
    done
    run rm -rf "$STATE"
}

case "${1:-}" in
    tools) command_tools ;;
    create) command_create ;;
    reset)
        [ "${2:-}" = --nodes ] || die "usage: lab.sh reset --nodes N"
        command_reset_nodes "${3:-}" ;;
    status) command_status ;;
    versions) command_versions ;;
    delete) command_delete ;;
    *) sed -n '2,37p' "$0" | sed 's/^# \{0,1\}//'; exit 2 ;;
esac
