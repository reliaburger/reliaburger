#!/usr/bin/env bash
# The Markdown record quotes values in backticks, inside single-quoted formats;
# remote commands are single-quoted on purpose, to expand on the node.
# shellcheck disable=SC2016
#
# The operations lane: the day-two operations the soak never runs, against
# a release candidate, on a fresh three-node cluster of its own. It builds
# the cluster as qualify-by-hand.sh does (docs/linux-servers.md typed into
# three disposable Lima VMs, by_hand_cluster.sh), with sealed council
# backups to file:///var/tmp/rb-council-backups on every node, and then:
#
# Recovering a lost council (the manual's operations chapter):
#   1. with the guide's hello app running, waits for sealed backups, then
#      stops every node and gathers each node's backups on node 1;
#   2. `relish council recover --from file://...` on node 1, which comes back
#      as a one-voter council on recovery epoch 1;
#   3. starts the old leader (or node 2, when node 1 led) without wiping it:
#      it must fence itself against the recovered council;
#   4. re-enrols it (`council re-enrol`) and the third node (`--force`, as it
#      never heard of the recovery), and waits for three voters, the hello
#      app and a `relish wtf` with nothing critical;
#   5. applies a second app, stops every node again, and recovers node 1
#      from its own Raft data this time (no --from): epoch 2, three voters
#      after re-enrolling the others, both apps there.
#
# Retiring a dead node, and the CRL fence (security-sesame.md §5.7):
#   6. node 3's certificate is admitted by nodes 1 and 2 (an mTLS handshake
#      on the reporting port, operations.py probe, from node 1);
#   7. node 3 is "powered off" (cut off from the other nodes, its Bun
#      killed: see power_off) and `relish decommission-node node-03
#      --workloads-stopped` retires it: the answer releases its catalogue
#      receipts, `council status` counts one retired identity, and a new
#      app becomes ready with node 3 still off;
#   8. node 3 reboots with its old identity, and nodes 1 and 2 refuse
#      its certificate;
#   9. the machine is wiped and enrols afresh as node-04 with a new join
#      token: admitted, alive, and its certificate accepted.
#
# The record (`DATE-vX.Y.Z-operations.md`) has each step's result and the
# council's state at each point. The VMs are deleted afterwards unless --keep
# is given or a step failed. It never touches a VM it didn't make.
#
# Usage:
#   qualify-operations.sh --base-url URL --record FILE [--qualified-digest SHA]
#                         [--ubuntu 24.04|26.04] [--vm-prefix NAME] [--keep]
#
# The options are qualify-by-hand.sh's. Exits 0 when every step passed, 1
# when one failed and 2 on a usage error.
set -euo pipefail

usage() {
    echo "usage: $0 --base-url URL --record FILE [--qualified-digest SHA] [--ubuntu 24.04|26.04] [--vm-prefix NAME] [--keep]" >&2
    exit 2
}
refuse() {
    echo "refusing: $*" >&2
    exit 2
}

base_url=
qualified_digest=
record=
ubuntu=24.04
keep=no
vm_prefix=rb-ops-$(od -An -N3 -tx1 /dev/urandom | tr -d ' \n')
while [[ $# -gt 0 ]]; do
    case $1 in
        --base-url) [[ $# -ge 2 ]] || usage; base_url=${2%/}; shift 2 ;;
        --qualified-digest) [[ $# -ge 2 ]] || usage; qualified_digest=$2; shift 2 ;;
        --record) [[ $# -ge 2 ]] || usage; record=$2; shift 2 ;;
        --ubuntu) [[ $# -ge 2 ]] || usage; ubuntu=$2; shift 2 ;;
        --vm-prefix) [[ $# -ge 2 ]] || usage; vm_prefix=$2; shift 2 ;;
        --keep) keep=yes; shift ;;
        -h | --help) sed -n '2,/^set -euo/p' "$0" | sed '$d; s/^# \{0,1\}//'; exit 0 ;;
        *) usage ;;
    esac
done
[[ -n $base_url && -n $record ]] || usage
[[ $base_url == https://* ]] || refuse "the base URL must be HTTPS"
[[ -z $qualified_digest || $qualified_digest =~ ^[0-9a-f]{64}$ ]] ||
    refuse "--qualified-digest must be a SHA-256 in lowercase hex"
[[ ! -e $record ]] || refuse "$record already exists; records are never overwritten"
[[ -d $(dirname "$record") ]] || refuse "no directory $(dirname "$record") for the record"
[[ $vm_prefix =~ ^rb-[a-z0-9-]+$ ]] || refuse "--vm-prefix must start with rb- and hold only a-z, 0-9 and -"
command -v limactl >/dev/null || refuse "limactl isn't installed"

here=$(cd "$(dirname "$0")" && pwd)
guide=$here/../../docs/linux-servers.md
work=$(mktemp -d "${TMPDIR:-/tmp}/rb-ops.XXXXXX")
# shellcheck source-path=SCRIPTDIR source=by_hand_cluster.sh
. "$here/by_hand_cluster.sh"

cleanup() {
    local status=$?
    if [[ $keep == no && $failed == no && $status == 0 ]]; then
        bh_delete_vms
        rm -rf "$work"
    else
        echo "kept: VMs ${vms[*]:-none}, work directory $work" >&2
    fi
}
trap cleanup EXIT
trap 'exit 1' INT TERM

backups=/var/tmp/rb-council-backups
data=/var/lib/reliaburger/data
key=/etc/reliaburger/prod-master.key
councils=()

# `relish council status -o json`, kept for the record under LABEL.
council_json() {
    node_relish council status -o json >"$work/council.json" 2>"$work/council.err" || true
    councils+=("$1")
    cp "$work/council.json" "$work/council-${#councils[@]}.json"
}
# Wait up to SECONDS for the council to pass operations.py council ARGS.
wait_council() {
    local label=$1 seconds=$2 deadline
    shift 2
    deadline=$((SECONDS + seconds))
    while true; do
        node_relish council status -o json >"$work/council.json" 2>"$work/council.err" || true
        if python3 "$here/operations.py" council "$work/council.json" "$@" >"$work/council.facts" 2>"$work/council.problems"; then
            council_json "$label"
            return 0
        fi
        if [[ $SECONDS -ge $deadline ]]; then
            council_json "$label (gave up)"
            return 1
        fi
        sleep 5
    done
}
problems() { tr '\n' ';' <"$work/council.problems" | sed 's/;$//'; cat "$work/council.err" 2>/dev/null | tr '\n' ' ' | tr '|' '/'; }
stop_bun() { on "$1" 'sudo systemctl stop reliaburger.service'; }
start_bun() { on "$1" 'sudo systemctl start reliaburger.service'; }
wtf_clean() { bh_wtf_clean "relish wtf ($1)" 180 || true; }
# Wait up to 300 s for APP to have N ready instances.
app_ready() {
    local app=$1 want=$2 deadline=$((SECONDS + 300)) ready=0
    while [[ $SECONDS -lt $deadline ]]; do
        node_relish apps "$app" -o json >"$work/apps.json" 2>/dev/null &&
            ready=$(python3 "$here/by_hand.py" ready "$work/apps.json") || ready=0
        [[ $ready -lt $want ]] || return 0
        sleep 5
    done
    return 1
}
# An app like the guide's hello, named NAME, with N replicas.
apply_app() {
    local name=$1 replicas=$2
    on 1 "sed -e 's/hello/$name/g' -e 's/^replicas = .*/replicas = $replicas/' hello.toml > $name.toml"
    node_relish apply "$name.toml" >>"$work/apply.log" 2>&1
}
# Node 1 probes HOST:9445 with the identity in /tmp/rb-probe/NODE.
probe() {
    on 1 "sudo python3 /tmp/rb-probe/operations.py probe $1 9445 /tmp/rb-probe/$2/node.crt /tmp/rb-probe/$2/node.key /etc/reliaburger/identity/root-ca.crt"
}
# Copy node N's identity into node 1's /tmp/rb-probe/NAME, through the host.
take_identity() {
    local node=$1 name=$2 file
    on 1 "sudo install -d -m 0700 /tmp/rb-probe/$name"
    for file in node.crt node.key; do
        on "$node" "sudo cat /etc/reliaburger/identity/$file" | on 1 "sudo install -m 0600 /dev/stdin /tmp/rb-probe/$name/$file"
    done
}

# "Power off": Lima's user-v2 network loses a VM that is stopped and started
# again (Lima 2.2.1 on macOS 27, 19 December 2026: its peers' ARP never
# resolves it again), so the lane cuts node N off from the other nodes and
# kills its Bun instead. A node nobody can reach and whose agent is gone is
# what the cluster sees of a powered-off one, and a cut-off node is "fenced
# externally" in decommission-node's terms. "Power on" is a reboot from
# inside the guest, which keeps the network, and clears the cut.
power_off() {
    local node=$1 others
    others=$(for index in 1 2 3; do [[ $index == "$node" ]] || printf '%s, ' "${addresses[index - 1]}"; done)
    on "$node" "sudo nft -f - <<EOF
table inet rb_power_cut {
    chain input { type filter hook input priority -400; ip saddr { ${others%, } } drop; }
    chain output { type filter hook output priority -400; ip daddr { ${others%, } } drop; }
}
EOF
        sudo systemctl kill --signal=SIGKILL reliaburger.service || true
        sudo systemctl stop reliaburger.service"
}
power_on() {
    local node=$1 before now
    before=$(on "$node" 'cat /proc/sys/kernel/random/boot_id')
    on "$node" 'sudo systemd-run --on-active=1 systemctl reboot' || true
    for _ in $(seq 1 100); do
        sleep 3
        now=$(timeout 20 limactl shell --workdir / "${vms[node - 1]}" cat /proc/sys/kernel/random/boot_id 2>/dev/null) || continue
        [[ $now == "$before" ]] || return 0
    done
    return 1
}

started=$(date -u +%Y-%m-%dT%H:%M:%SZ)
bh_candidate "$base_url" "$qualified_digest" || refuse "the candidate couldn't be fetched or isn't the qualified one"
echo "candidate: $candidate_version ($candidate_commit), work: $work"
bh_create_vms
echo "VMs: ${vms[*]} at ${addresses[*]}"
for node in 1 2 3; do on "$node" "sudo install -d -m 0700 $backups"; done
cat >"$work/extra.toml" <<EOF
[cluster.backup]
url = "file://$backups"
interval_secs = 30
EOF
python3 "$here/by_hand.py" render "$guide" "$work/steps" \
    --addresses "$(IFS=,; echo "${addresses[*]}")" --version "$candidate_version" --base-url "$base_url" \
    --extra-toml "$work/extra.toml"
bh_build "$work/steps" || true
[[ $failed == yes ]] || bh_check_installed

# 1. Backups of a council that holds the hello app, then every node down.
old="node-02"
if [[ $failed == no ]]; then
    if wait_council "built" 300 --voters 3; then
        read -r leader _ <"$work/council.facts"
        old=$(python3 "$here/operations.py" old-leader "$leader")
        pass "three voters" "leader $leader"
    else
        fail "three voters" "$(problems)"
    fi
fi
if [[ $failed == no ]]; then
    # Two intervals past the apply, and one more for the export.
    sleep 90
    for node in 3 2 1; do stop_bun "$node"; done
    for node in 2 3; do
        on "$node" "sudo tar -C $backups -cf - ." | on 1 "sudo tar -C $backups -xf -"
    done
    on 1 "sudo relish council backups --from file://$backups" >"$work/backups.txt" 2>&1 || true
    count=$(grep -c 'council-e' "$work/backups.txt" || true)
    if [[ $count -ge 1 ]]; then
        pass "sealed backups" "$count backups gathered on node 1 after stopping every node"
    else
        fail "sealed backups" "none listed: $(tail -2 "$work/backups.txt" | tr '\n' ' ')"
    fi
fi

# 2. Recover node 1 from the newest backup.
if [[ $failed == no ]]; then
    if on 1 "sudo relish council recover --data-dir $data --from file://$backups --master-key $key" >"$work/recover-1.txt" 2>&1; then
        start_bun 1
        if wait_council "recovered from a backup" 300 --voters 1 --epoch-at-least 1; then
            pass "council recover --from file://" "node 1 restored the newest backup and leads a one-voter council on epoch $(awk '{print $2}' "$work/council.facts")"
        else
            fail "council recover --from file://" "after the restore: $(problems)"
        fi
    else
        fail "council recover --from file://" "exit $?: $(tail -3 "$work/recover-1.txt" | tr '\n' ' ')"
    fi
fi

# 3. The old leader, back unwiped, must fence itself.
if [[ $failed == no ]]; then
    old_node=${old#node-0}
    start_bun "$old_node"
    deadline=$((SECONDS + 180))
    fenced=no
    while [[ $SECONDS -lt $deadline ]]; do
        node_relish council status -o json >"$work/council.json" 2>/dev/null || true
        if python3 "$here/operations.py" fenced "$work/council.json" "$old"; then fenced=yes; break; fi
        sleep 5
    done
    council_json "the old leader back"
    if [[ $fenced == yes ]]; then
        pass "the old council's leader refused" "$old came back unwiped and fenced itself against the recovered council"
    else
        fail "the old council's leader refused" "$old isn't listed as fenced after 180 s"
    fi
fi

# 4. Re-enrol both old voters and wait for the council to grow back.
rejoin_old_voters() {
    local node name
    for node in 2 3; do
        name="node-0$node"
        stop_bun "$node"
        if [[ $name == "${1:-}" ]]; then
            on "$node" "sudo relish council re-enrol --data-dir $data" >>"$work/re-enrol.txt" 2>&1 || return 1
        else
            on "$node" "sudo relish council re-enrol --data-dir $data --force" >>"$work/re-enrol.txt" 2>&1 || return 1
        fi
        start_bun "$node"
    done
}
if [[ $failed == no ]]; then
    if rejoin_old_voters "$old"; then
        if wait_council "re-enrolled" 600 --voters 3 --epoch-at-least 1; then
            pass "council re-enrol" "$old re-enrolled from its fence, the other with --force; three voters on epoch 1"
        else
            fail "council re-enrol" "$(problems)"
        fi
    else
        fail "council re-enrol" "$(tail -3 "$work/re-enrol.txt" | tr '\n' ' ')"
    fi
fi
if [[ $failed == no ]]; then
    if app_ready hello 3; then pass "the app applied before the backup" "hello has 3 ready instances"; else fail "the app applied before the backup" "hello isn't back"; fi
    wtf_clean "after a recovery from a backup"
fi

# 5. Again, from a stopped voter's own Raft data.
if [[ $failed == no ]]; then
    if apply_app after-backup 1 && app_ready after-backup 1; then
        for node in 3 2 1; do stop_bun "$node"; done
        if on 1 "sudo relish council recover --data-dir $data --master-key $key" >"$work/recover-2.txt" 2>&1; then
            start_bun 1
            if wait_council "recovered from Raft data" 300 --voters 1 --epoch-at-least 2 && rejoin_old_voters &&
                wait_council "re-enrolled again" 600 --voters 3 --epoch-at-least 2; then
                pass "council recover from a voter's data" "node 1 rebuilt the council from its snapshot and log; three voters on epoch 2"
            else
                fail "council recover from a voter's data" "$(problems)"
            fi
        else
            fail "council recover from a voter's data" "exit $?: $(tail -3 "$work/recover-2.txt" | tr '\n' ' ')"
        fi
    else
        fail "council recover from a voter's data" "the after-backup app never became ready"
    fi
fi
if [[ $failed == no ]]; then
    if app_ready hello 3 && app_ready after-backup 1; then
        pass "both apps after the second recovery" "hello 3 ready, after-backup 1 ready"
    else
        fail "both apps after the second recovery" "an app is missing or not ready"
    fi
    wtf_clean "after a recovery from Raft data"
fi

# 6. Node 3's certificate, before it's retired.
if [[ $failed == no ]]; then
    on 1 'sudo install -d -m 0700 /tmp/rb-probe'
    limactl copy "$here/operations.py" "${vms[0]}:/tmp/operations.py" >/dev/null
    on 1 'sudo install -m 0644 /tmp/operations.py /tmp/rb-probe/operations.py'
    take_identity 3 node-03
    before=("$(probe "${addresses[0]}" node-03)" "$(probe "${addresses[1]}" node-03)")
    if [[ ${before[0]} == admitted && ${before[1]} == admitted ]]; then
        pass "node 3's certificate before" "nodes 1 and 2 admit it on the reporting port"
    else
        fail "node 3's certificate before" "node 1: ${before[0]}; node 2: ${before[1]}"
    fi
fi

# 7. Power node 3 off and retire it.
if [[ $failed == no ]]; then
    power_off 3 >>"$work/power.log" 2>&1
    if node_relish decommission-node node-03 --workloads-stopped --reason '"qualify-operations: powered off"' -o json \
        >"$work/retirement.json" 2>"$work/retirement.err" &&
        python3 "$here/operations.py" retirement "$work/retirement.json" node-03 2>"$work/retirement.problems"; then
        pass "decommission-node" "node-03 retired; its catalogue receipts released (released_endpoint_consumer)"
    else
        fail "decommission-node" "$(cat "$work/retirement.err" "$work/retirement.problems" 2>/dev/null | tr '\n' ' ')"
    fi
fi
if [[ $failed == no ]]; then
    council_json "node 3 retired"
    read -r _ _ retired _ < <(python3 "$here/operations.py" council "$work/council.json" 2>/dev/null || true)
    if [[ ${retired:-0} == 1 ]]; then pass "one retired identity" "council status: 1 of 65536"; else fail "one retired identity" "council status counts ${retired:-none}"; fi
    if apply_app after-retire 2 && app_ready after-retire 2; then
        pass "the catalogue moves on" "a new app has 2 ready instances with node 3 still off"
    else
        fail "the catalogue moves on" "after-retire didn't become ready"
    fi
fi

# 8. Node 3 back, with the identity it had: refused.
if [[ $failed == no ]]; then
    power_on 3 >>"$work/power.log" 2>&1 || fail "node 3 back on" "it didn't come back from its reboot; see power.log"
    deadline=$((SECONDS + 60))
    while true; do
        after=("$(probe "${addresses[0]}" node-03)" "$(probe "${addresses[1]}" node-03)")
        [[ ${after[0]} != refused* || ${after[1]} != refused* ]] || break
        [[ $SECONDS -lt $deadline ]] || break
        sleep 5
    done
    if [[ ${after[0]} == refused* && ${after[1]} == refused* ]]; then
        pass "the CRL fence" "with node 3 running again, nodes 1 and 2 refuse its certificate (${after[0]})"
    else
        fail "the CRL fence" "node 1: ${after[0]}; node 2: ${after[1]}"
    fi
fi

# 9. The machine enrols afresh, as node-04.
if [[ $failed == no ]]; then
    on 3 "set -e
        sudo systemctl disable --now reliaburger.service
        sudo rm -rf /var/lib/reliaburger/* /etc/reliaburger/identity/*
        sudo nft delete table ip reliaburger_fw 2>/dev/null || true
        sudo nft delete table ip6 reliaburger_fw 2>/dev/null || true" >>"$work/fresh.log" 2>&1
    # A fresh boot, so nothing the old identity ran survives.
    power_on 3 >>"$work/power.log" 2>&1
    on 1 'export RELIABURGER_CA_CERT="$HOME/.reliaburger/root-ca.crt" RELIABURGER_ENDPOINT="https://127.0.0.1:9117"
        RELIABURGER_TOKEN="$(cat ~/.reliaburger/admin.token)"; export RELIABURGER_TOKEN
        relish join-token create --node-id node-04 --ttl 15m' 2>>"$work/fresh.log" |
        on 3 'install -m 0600 /dev/stdin ~/node-04.join'
    if on 3 "set -e
        sudo relish join --token-file ~/node-04.join --node-id node-04 --identity-dir /etc/reliaburger/identity \
            --ca-fingerprint '$fingerprint' https://${addresses[0]}:9117 && rm ~/node-04.join
        sudo sed -i 's/^name = \"node-03\"/name = \"node-04\"/' /etc/reliaburger/node.toml
        sudo systemctl enable --now reliaburger.service" >>"$work/fresh.log" 2>&1; then
        deadline=$((SECONDS + 300))
        while true; do
            node_relish nodes -o json >"$work/nodes.json" 2>/dev/null || true
            grep -qx node-04 <<<"$(python3 "$here/operations.py" alive "$work/nodes.json" 2>/dev/null)" && break
            [[ $SECONDS -lt $deadline ]] || break
            sleep 5
        done
        if grep -qx node-04 <<<"$(python3 "$here/operations.py" alive "$work/nodes.json" 2>/dev/null)"; then
            take_identity 3 node-04
            fresh=$(probe "${addresses[0]}" node-04)
            if [[ $fresh == admitted ]]; then
                pass "a fresh join" "the machine enrolled as node-04 with a new join token, is alive, and node 1 admits its certificate"
            else
                fail "a fresh join" "node-04 is alive, but node 1 says: $fresh"
            fi
        else
            fail "a fresh join" "node-04 never showed alive in relish nodes"
        fi
    else
        fail "a fresh join" "$(tail -3 "$work/fresh.log" | tr '\n' ' ')"
    fi
fi
if [[ $failed == no ]]; then
    if wait_council "node-04 joined" 600 --voters 3 --epoch-at-least 2; then
        pass "three voters again" "leader $(awk '{print $1}' "$work/council.facts"), one retired identity"
    else
        fail "three voters again" "$(problems)"
    fi
fi

finished=$(date -u +%Y-%m-%dT%H:%M:%SZ)
verdict=PASS
[[ $failed == no ]] || verdict=FAIL
{
    printf '# Operations lane: %s\n\n' "$verdict"
    printf '%s to %s. `scripts/release/qualify-operations.sh` built a cluster by hand on three disposable Lima VMs, recovered its council twice, retired a node and enrolled its machine afresh.\n\n' "$started" "$finished"
    printf '| | |\n|---|---|\n'
    printf '| Candidate | `%s/candidate.json`, SHA-256 `%s` |\n' "$base_url" "$candidate_digest"
    printf '| Version | %s (`%s`) |\n' "$candidate_version" "$candidate_commit"
    printf '| Host | %s, %s |\n' "$(sw_vers -productName 2>/dev/null || uname -s) $(sw_vers -productVersion 2>/dev/null || uname -r)" "$(uname -m)"
    printf '| Lima | %s |\n' "$(limactl --version)"
    printf '| Guests | Ubuntu %s, %s |\n' "$ubuntu" "${addresses[*]:-none}"
    printf '| Backups | `file://%s` on every node, every 30 s |\n\n' "$backups"
    printf '| Step | Result | Detail |\n|---|---|---|\n'
    printf '%s\n' "${results[@]}"
    if [[ ${#guest_notes[@]} -gt 0 ]]; then
        printf '\n## Guest repairs\n\n'
        printf -- '- %s\n' "${guest_notes[@]}"
    fi
    printf '\n## The council at each point\n\n'
    for index in "${!councils[@]}"; do
        printf '### %s\n\n```json\n' "${councils[$index]}"
        python3 -c 'import json, sys; print(json.dumps(json.load(open(sys.argv[1]))["summary"], indent=1))' \
            "$work/council-$((index + 1)).json" 2>/dev/null || cat "$work/council-$((index + 1)).json"
        printf '```\n\n'
    done
    for file in backups.txt recover-1.txt re-enrol.txt recover-2.txt retirement.json fresh.log wtf.txt; do
        [[ -s $work/$file ]] || continue
        printf '## %s\n\n```\n%s\n```\n\n' "$file" "$(tail -60 "$work/$file")"
    done
    printf '## Power off and on\n\nLima'"'"'s user-v2 network loses a VM that is stopped and started again, so "power off" cuts node 3 off from the other nodes with an nftables table and kills its Bun, and "power on" reboots it from inside the guest, which clears the cut.\n\n'
    printf '## How the cluster was built\n\nAs `qualify-by-hand.sh` builds it, with this added to every node.toml:\n\n```toml\n'
    cat "$work/extra.toml"
    printf '```\n'
} >"$record"
echo "record: $record"
[[ $failed == no ]]
