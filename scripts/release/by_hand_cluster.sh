# shellcheck shell=bash
# The caller sets and reads the globals below; remote commands are single-quoted
# on purpose, to expand on the node.
# shellcheck disable=SC2154,SC2034,SC2016
# Sourced by qualify-by-hand.sh and qualify-operations.sh: three disposable
# Lima VMs, and a cluster built on them by typing docs/linux-servers.md's
# steps, as by_hand.py renders them. The caller sets these before sourcing:
#
#   here        scripts/release
#   work        a scratch directory of the run's own
#   vm_prefix   the VMs' name prefix; they are PREFIX-1 to PREFIX-3
#   ubuntu      24.04 or 26.04
#
# and gets: vms (the names), addresses (each VM's address on the user-v2
# network), results (the record's step rows), failed (yes or no), pass and
# fail, on (run a command on a node), node_relish (relish on node 1 with the
# guide's environment), bh_create_vms, bh_candidate, bh_build and
# bh_delete_vms. It never touches a VM whose name doesn't start with
# vm_prefix.

vms=()
addresses=()
results=()
guest_notes=()
failed=no
candidate_version=
candidate_commit=
candidate_digest=
fingerprint=

pass() { results+=("| $1 | PASS | $2 |"); echo "PASS: $1"; }
fail() { results+=("| $1 | FAIL | $2 |"); echo "FAIL: $1: $2" >&2; failed=yes; }

# Run a shell command on node N (1-based), from the login user's home.
on() {
    local node=$1
    shift
    limactl shell --workdir / "${vms[node - 1]}" bash -c "cd ~ && $*"
}

# relish on node 1 with §3.4's environment, as the reader's shell has it.
node_relish() {
    on 1 'export RELIABURGER_CA_CERT="$HOME/.reliaburger/root-ca.crt" RELIABURGER_ENDPOINT="https://127.0.0.1:9117"
        RELIABURGER_TOKEN="$(cat ~/.reliaburger/admin.token)"; export RELIABURGER_TOKEN; relish '"$*"
}

bh_create_vms() {
    local template=$here/ssh-setup-vm.yaml codename
    case $ubuntu in
        24.04) codename=noble ;;
        26.04) codename=resolute ;;
        *) echo "refusing: --ubuntu takes 24.04 or 26.04, not $ubuntu" >&2; return 2 ;;
    esac
    if [[ $codename != noble ]]; then
        sed "s/noble/$codename/g" "$template" >"$work/vm.yaml"
        template=$work/vm.yaml
    fi
    local index vm
    for index in 1 2 3; do vms+=("$vm_prefix-$index"); done
    for vm in "${vms[@]}"; do
        if limactl list --format '{{.Name}}' | grep -qx "$vm"; then
            echo "refusing: a VM named $vm already exists" >&2
            vms=()
            return 2
        fi
    done
    for vm in "${vms[@]}"; do limactl create --name "$vm" --tty=false "$template" >"$work/lima-$vm.log" 2>&1; done
    for vm in "${vms[@]}"; do limactl start "$vm" >>"$work/lima-$vm.log" 2>&1 & done
    # Some guests boot with systemd-logind spinning, which holds every new
    # login, and limactl start with it (qualify-ssh-setup.sh has the story).
    # That's the guest, not Reliaburger: replace it and say so in the record.
    local repairs=0
    while [[ -n $(jobs -r) && $repairs -lt 60 ]]; do
        sleep 10
        repairs=$((repairs + 1))
        for vm in "${vms[@]}"; do bh_repair_logind "$vm"; done
    done
    wait
    for vm in "${vms[@]}"; do bh_repair_logind "$vm"; done
    for index in 1 2 3; do
        addresses+=("$(on "$index" "ip -4 -o addr show scope global | awk 'NR == 1 { split(\$4, a, \"/\"); print a[1] }'")")
    done
}

bh_repair_logind() {
    local vm=$1 used
    # CPU ticks logind used over two seconds; 100 a second is one whole core.
    used=$(timeout 20 limactl shell --workdir / "$vm" bash -c 'p=$(pidof systemd-logind) || exit 0
        a=$(awk "{print \$14+\$15}" /proc/$p/stat); sleep 2
        b=$(awk "{print \$14+\$15}" /proc/$p/stat); echo $((b - a))' 2>/dev/null || echo 0)
    if [[ ${used:-0} -gt 150 ]]; then
        timeout 30 limactl shell --workdir / "$vm" bash -c 'sudo kill -9 "$(pidof systemd-logind)"; sleep 2
            sudo systemctl start systemd-logind' >/dev/null 2>&1 || true
        guest_notes+=("$vm: systemd-logind was spinning ($used of 200 ticks in 2 s); the harness replaced it")
    fi
}

bh_delete_vms() {
    local vm
    for vm in "${vms[@]}"; do
        if [[ $vm == "$vm_prefix"-* ]]; then
            limactl delete --force "$vm" >/dev/null 2>&1 || true
        fi
    done
}

# Fetch candidate.json from BASE_URL, check its digest against DIGEST (if
# any), and set candidate_version and candidate_commit.
bh_candidate() {
    local base_url=$1 digest=$2
    curl -fsSL --retry 3 -o "$work/candidate.json" "$base_url/candidate.json" || {
        echo "no candidate.json at $base_url" >&2
        return 1
    }
    candidate_digest=$(shasum -a 256 "$work/candidate.json" | awk '{print $1}')
    if [[ -n $digest && $candidate_digest != "$digest" ]]; then
        echo "candidate.json has SHA-256 $candidate_digest, not the qualified $digest" >&2
        return 1
    fi
    read -r candidate_version candidate_commit < <(python3 -c 'import json, sys
record = json.load(open(sys.argv[1])); print(record["version"], record["commit"])' "$work/candidate.json")
}

# One step of steps.tsv: copy its file to the node and run it there, until
# it succeeds or its retry window ends.
bh_run_file() {
    local node=$1 file=$2 retry=$3 log=$4 deadline
    sed "s/__ROOT_CA_FINGERPRINT__/${fingerprint:-__ROOT_CA_FINGERPRINT__}/g" "$file" >"$work/step.sh"
    limactl copy "$work/step.sh" "${vms[node - 1]}:/tmp/rb-step.sh" >>"$log" 2>&1 || return 1
    deadline=$((SECONDS + retry))
    while true; do
        on "$node" 'bash -euo pipefail /tmp/rb-step.sh' >>"$log" 2>&1 && return 0
        [[ $SECONDS -lt $deadline ]] || return 1
        echo "(retrying)" >>"$log"
        sleep 5
    done
}

bh_install_file() {
    local node=$1 file=$2 path=$3 owner=$4 log=$5
    limactl copy "$file" "${vms[node - 1]}:/tmp/rb-file" >>"$log" 2>&1 || return 1
    if [[ $owner == root ]]; then
        on "$node" "sudo install -m 0644 -o root -g root /tmp/rb-file $path && rm /tmp/rb-file" >>"$log" 2>&1
    else
        on "$node" "install -m 0644 /tmp/rb-file $path && rm /tmp/rb-file" >>"$log" 2>&1
    fi
}

bh_pipe() {
    local node=$1 left=$2 target=$3 right=$4 log=$5
    limactl copy "$left" "${vms[node - 1]}:/tmp/rb-left.sh" >>"$log" 2>&1 || return 1
    limactl copy "$right" "${vms[target - 1]}:/tmp/rb-right.sh" >>"$log" 2>&1 || return 1
    on "$node" 'bash -euo pipefail /tmp/rb-left.sh; rm /tmp/rb-left.sh' 2>>"$log" |
        on "$target" 'bash -euo pipefail /tmp/rb-right.sh; rm /tmp/rb-right.sh' >>"$log" 2>&1
}

# Type every step by_hand.py rendered into STEPS, in order, stopping at the
# first that fails. Each step's log goes to STEPS/NNN.log, and the record's
# transcript to STEPS/transcript.md.
bh_build() {
    local steps=$1 id kind node section retry label file extra target started status log last='' outcome
    : >"$steps/transcript.md"
    # The steps come in on descriptor 3: limactl shell reads standard input.
    while IFS=$'\t' read -r -u 3 id kind node section retry label file extra target; do
        [[ $failed == no ]] || return 1
        log=$steps/$id.log
        started=$SECONDS
        status=0
        case $kind in
            run) bh_run_file "$node" "$steps/$file" "$retry" "$log" || status=$? ;;
            file | edit) bh_install_file "$node" "$steps/$file" "$extra" root "$log" || status=$? ;;
            userfile) bh_install_file "$node" "$steps/$file" "$extra" user "$log" || status=$? ;;
            pipe) bh_pipe "$node" "$steps/$file" "$extra" "$steps/$target" "$log" || status=$? ;;
            *) echo "unknown step kind $kind" >"$log"; status=2 ;;
        esac
        outcome=ok
        [[ $status == 0 ]] || outcome="FAILED, exit $status"
        {
            printf '### %s. §%s %s (node %s%s): %s\n\n' "$id" "$section" "$label" "$node" \
                "$([[ $kind == pipe ]] && echo " to node $extra")" "$outcome"
            case $kind in
                file | edit | userfile) printf 'Wrote `%s`:\n\n```\n' "$extra" ;;
                *) printf '```sh\n' ;;
            esac
            sed "s/__ROOT_CA_FINGERPRINT__/${fingerprint:-__ROOT_CA_FINGERPRINT__}/g" "$steps/$file"
            [[ $kind != pipe ]] || { printf '# piped into node %s:\n' "$extra"; cat "$steps/$target"; }
            printf '```\n\n'
        } >>"$steps/transcript.md"
        if [[ $status != 0 ]]; then
            fail "§$section $label (node $node)" "exit $status after $((SECONDS - started)) s: $(tail -3 "$log" | tr '\n' ' ' | tr '|' '/')"
            return 1
        fi
        if [[ $label == "relish init" ]]; then
            fingerprint=$(python3 "$here/by_hand.py" fingerprint "$log") || {
                fail "§3.1 relish init (node 1)" "printed no sha256: root CA fingerprint"
                return 1
            }
        fi
        echo "ok: $id §$section $label (node $node, $((SECONDS - started)) s)"
        last=$section
    done 3<"$steps/steps.tsv"
    pass "the guide's steps, §1 to §$last" "$(wc -l <"$steps/steps.tsv" | tr -d ' ') steps, each exit 0; root CA $fingerprint"
}

# Check that every node runs the candidate's bun and relish.
bh_check_installed() {
    local index arch digests problems=()
    for index in 1 2 3; do
        arch=$(on "$index" 'uname -m')
        [[ $arch != arm64 ]] || arch=aarch64
        digests=$(on "$index" "sha256sum \$(readlink -f /usr/local/bin/bun) /usr/local/bin/relish | awk '{print \$1}'")
        python3 "$here/by_hand.py" installed "$work/candidate.json" "bun-linux-$arch" "$(sed -n 1p <<<"$digests")" \
            2>>"$work/installed.log" || problems+=("node $index bun")
        python3 "$here/by_hand.py" installed "$work/candidate.json" "relish-linux-$arch" "$(sed -n 2p <<<"$digests")" \
            2>>"$work/installed.log" || problems+=("node $index relish")
    done
    if [[ ${#problems[@]} -eq 0 ]]; then
        pass "the candidate's binaries" "every node's bun and relish match candidate.json (SHA-256 $candidate_digest)"
    else
        fail "the candidate's binaries" "${problems[*]}: $(tr '\n' ' ' <"$work/installed.log")"
    fi
}

# `relish wtf` on node 1 with nothing critical, within SECONDS: right after
# the cluster changes, the catalogue can take a little while to catch up
# with instances that are already ready, as a reader running it twice sees.
bh_wtf_clean() {
    local label=$1 began=$SECONDS deadline=$((SECONDS + $2)) summary
    while true; do
        node_relish wtf >"$work/wtf.txt" 2>&1 || true
        summary=$(grep -m1 '^Summary:' "$work/wtf.txt" || echo "no summary")
        if grep -q '^Summary: 0 critical' "$work/wtf.txt"; then
            pass "$label" "$summary$([[ $((SECONDS - began)) -lt 5 ]] || echo ", after $((SECONDS - began)) s")"
            return 0
        fi
        if [[ $SECONDS -ge $deadline ]]; then
            fail "$label" "$summary, still after $((SECONDS - began)) s: $(grep -E '^[a-z-]+ +critical' "$work/wtf.txt" | tr -s ' ' | tr '\n' ';' | tr '|' '/')"
            return 1
        fi
        sleep 10
    done
}

# Wait up to SECONDS for `relish status` on node 1 to show N/N voters.
bh_wait_voters() {
    local want=$1 deadline=$((SECONDS + $2)) found
    while true; do
        node_relish status >"$work/status.txt" 2>&1 || true
        found=$(python3 "$here/by_hand.py" voters "$work/status.txt" || true)
        [[ $found != "$want $want" ]] || return 0
        [[ $SECONDS -lt $deadline ]] || return 1
        sleep 5
    done
}
