#!/usr/bin/env bash
# The Markdown record quotes values in backticks, inside single-quoted formats.
# shellcheck disable=SC2016
#
# relish setup --ssh, end to end (#1529): create disposable Lima VMs (three,
# or --machines N) from ssh-setup-vm.yaml, build a cluster on them over SSH exactly as an
# operator would, and check it:
#
#   1. setup --ssh finishes, with hello answering through the ingress;
#   2. relish status shows every node and a full council, and relish wtf
#      finds nothing critical; past seven machines the rest run without a
#      council seat, so every node's Bun must also have kept its pid, with
#      no restarts and its API listening, three minutes on (#1477);
#   3. the same command again resumes and finishes without changing a node;
#   4. a second operator, with a fresh RELIABURGER_HOME, is refused on the
#      same machines before anything is written, and Bun keeps its pid.
#
# --agent-cloud-init runs the agent playbook's path as well (#2557). Each VM
# gets the manual's agent-cloud-init block, verbatim but for a throwaway
# key, as its user-data, and the operator logs in as the `reliaburger` user
# it makes. Lima writes its own user-data, so the block arrives as a second
# cloud-init instance: a NoCloud seed with a new instance-id, read on a real
# reboot. Setup runs with -o json, and the run also checks that
#
#   0. setup without --accept-new-host-keys stops at the first contact with
#      `host_key_unknown`, exit 4, a hint naming the flag, and no machine
#      touched (#2557, gap 1);
#   1. stdout is one relish.agent envelope with the fields the playbook quotes, and
#      its teardown is the `setup --ssh ... --remove --yes` command; with the
#      flag, each node's host_key is newly accepted and holds the machine's
#      own ED25519 fingerprint, read through Lima, as a console shows it;
#   1b. then plain ssh works: cloud-init is done, and the user logs in by key
#      with BatchMode and runs sudo without a password;
#   3b. a machine whose host key changed is refused with `host_key_changed`,
#      even with the flag, and its recorded key stays; the removal refuses a
#      machine whose key isn't recorded with `host_key_unknown`;
#   5. each `next` command succeeds and the `app` address answers;
#   6. the teardown command removes the cluster from every machine (#2574):
#      none has the unit, /etc/reliaburger, /var/lib/reliaburger, the
#      binaries, a reliaburger nftables table, an eBPF pin or Bun running,
#      before a reboot or after one, and this machine's state for the
#      cluster is gone; run again, it finds every machine already clean.
#
# The VMs then live in their own LIMA_HOME, never the default one.
#
# It writes a Markdown record with each step's result and the setup's
# timings. The VMs are deleted afterwards unless --keep is given or a step
# failed, so the evidence survives. It never touches a VM it didn't make.
#
# The operator's ssh reaches each VM on Lima's forwarded port with Lima's
# key, through a wrapper ssh first on PATH: the same job a user's
# ~/.ssh/config does. With --agent-cloud-init it keeps host keys in a fresh
# known_hosts of the run's own and checks them as ssh does by default, so
# setup meets each machine for the first time, and setup runs with
# --accept-new-host-keys; otherwise it skips host keys. Arguments after --
# go to relish setup --ssh, for example --development-binaries DIR or
# --release-mirror URL; without them it installs the published release
# matching RELISH's version.
#
# As a gate lane (from 0.4.1), give --base-url URL (a staging pre-release's
# download URL) and --qualified-digest SHA in place of --relish: it fetches
# candidate.json, checks its digest, fetches the candidate's relish for this
# host and checks it against candidate.json, and passes --release-mirror URL
# to setup, so the nodes install the same candidate.
set -euo pipefail

usage() {
    echo "usage: $0 (--relish PATH | --base-url URL [--qualified-digest SHA]) --record FILE [--machines N] [--ubuntu 24.04|26.04] [--agent-cloud-init] [--keep] [-- SETUP_OPTIONS...]" >&2
    exit 2
}

refuse() {
    echo "refusing: $*" >&2
    exit 2
}

relish=
base_url=
qualified_digest=
record=
keep=no
agent=no
machines=3
ubuntu=24.04
setup_options=()
while [[ $# -gt 0 ]]; do
    case $1 in
        --keep) keep=yes; shift ;;
        --agent-cloud-init) agent=yes; shift ;;
        --machines) [[ $# -ge 2 ]] || usage; machines=$2; shift 2 ;;
        --ubuntu) [[ $# -ge 2 ]] || usage; ubuntu=$2; shift 2 ;;
        --relish) [[ $# -ge 2 ]] || usage; relish=$2; shift 2 ;;
        --base-url) [[ $# -ge 2 ]] || usage; base_url=${2%/}; shift 2 ;;
        --qualified-digest) [[ $# -ge 2 ]] || usage; qualified_digest=$2; shift 2 ;;
        --record) [[ $# -ge 2 ]] || usage; record=$2; shift 2 ;;
        --) shift; setup_options=("$@"); break ;;
        *) usage ;;
    esac
done
[[ -n $record && ( -n $relish || -n $base_url ) ]] || usage
[[ -z $relish || -z $base_url ]] || refuse "--relish or --base-url, not both"
[[ -z $base_url || $base_url == https://* ]] || refuse "the base URL must be HTTPS"
[[ -z $qualified_digest || $qualified_digest =~ ^[0-9a-f]{64}$ ]] ||
    refuse "--qualified-digest must be a SHA-256 in lowercase hex"
[[ ! -e $record ]] || refuse "$record already exists; records are never overwritten"
# The template names 24.04's cloud images; 26.04's (#1559) differ only in
# the release's code name.
case $ubuntu in
    24.04) codename=noble ;;
    26.04) codename=resolute ;;
    *) refuse "--ubuntu takes 24.04 or 26.04, not $ubuntu" ;;
esac
[[ -n $base_url || -x $relish ]] || refuse "$relish isn't an executable relish"
[[ $machines =~ ^[1-9][0-9]*$ ]] || refuse "--machines needs a whole number of machines, not $machines"
[[ -d $(dirname "$record") ]] || refuse "no directory $(dirname "$record") for the record"
command -v limactl >/dev/null || refuse "limactl isn't installed"

here=$(cd "$(dirname "$0")" && pwd)
template=$here/ssh-setup-vm.yaml
run=$(od -An -N3 -tx1 /dev/urandom | tr -d ' \n')
vms=()
for index in $(seq 1 "$machines"); do vms+=("rb-sshq-$run-$index"); done
# The council: one seat per machine up to seven, the largest odd number of
# them voting.
seats=$((machines < 7 ? machines : 7))
voters=$((seats % 2 == 1 ? seats : seats - 1))
work=$(mktemp -d "${TMPDIR:-/tmp}/rb-sshq.XXXXXX")
if [[ $codename != noble ]]; then
    sed "s/noble/$codename/g" "$template" >"$work/ssh-setup-vm.yaml"
    template=$work/ssh-setup-vm.yaml
fi
home=$work/home
mkdir -p "$home" "$work/bin"
candidate_digest=
if [[ -n $base_url ]]; then
    case $(uname -s)-$(uname -m) in
        Darwin-arm64) asset="relish-macos-aarch64" ;;
        Linux-x86_64) asset="relish-linux-x86_64" ;;
        Linux-aarch64) asset="relish-linux-aarch64" ;;
        *) refuse "no relish in a release for $(uname -s) $(uname -m)" ;;
    esac
    curl -fsSL --retry 3 -o "$work/candidate.json" "$base_url/candidate.json" ||
        refuse "no candidate.json at $base_url"
    candidate_digest=$(shasum -a 256 "$work/candidate.json" | awk '{print $1}')
    [[ -z $qualified_digest || $candidate_digest == "$qualified_digest" ]] ||
        refuse "candidate.json has SHA-256 $candidate_digest, not the qualified $qualified_digest"
    curl -fsSL --retry 3 -o "$work/relish" "$base_url/$asset" || refuse "no $asset at $base_url"
    chmod 755 "$work/relish"
    python3 "$here/process_runtime.py" verify "$work/candidate.json" "$asset" "$work/relish" ||
        refuse "the downloaded $asset isn't the candidate's"
    relish=$work/relish
    setup_options+=(--release-mirror "$base_url")
fi
login=$USER
identity=${LIMA_HOME:-$HOME/.lima}/_config/user
if [[ $agent == yes ]]; then
    # A short path: Lima's control sockets must fit in 104 bytes.
    LIMA_HOME=$(mktemp -d /tmp/rbsa.XXXXXX)/lima
    export LIMA_HOME
    login=reliaburger
    identity=$work/agent-key
    ssh-keygen -q -t ed25519 -N "" -C "qualify-ssh-setup throwaway $run" -f "$identity"
    python3 "$here/agent_setup.py" cloud-init "$here/../../docs/manual/16_working-with-an-ai-agent.md" \
        "$identity.pub" >"$work/user-data"
fi

# The wrapper: the operator's key, and no host-key prompts for VMs made a
# minute ago. On the agent's path, host keys are checked as a person's ssh
# checks them, against the run's own known_hosts, which starts empty
# (RB_QUALIFY_KNOWN_HOSTS names another, for the removal's check).
if [[ $agent == yes ]]; then
    host_keys="-o UserKnownHostsFile=\${RB_QUALIFY_KNOWN_HOSTS:-$work/known_hosts} -o GlobalKnownHostsFile=/dev/null"
else
    host_keys="-o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null"
fi
cat >"$work/bin/ssh" <<EOF
#!/bin/sh
exec /usr/bin/ssh -i "$identity" -o IdentitiesOnly=yes \\
    $host_keys -o LogLevel=ERROR "\$@"
EOF
chmod +x "$work/bin/ssh"
# The harness's own logins before setup, which record no host key.
harness_ssh() {
    /usr/bin/ssh -i "$identity" -o IdentitiesOnly=yes -o StrictHostKeyChecking=no \
        -o UserKnownHostsFile=/dev/null -o LogLevel=ERROR "$@"
}
export PATH=$work/bin:$PATH

failed=no
results=()
pass() { results+=("| $1 | PASS | $2 |"); echo "PASS: $1"; }
fail() { results+=("| $1 | FAIL | $2 |"); echo "FAIL: $1: $2" >&2; failed=yes; }

cleanup() {
    if [[ $keep == no && $failed == no ]]; then
        for vm in "${vms[@]}"; do limactl delete --force "$vm" >/dev/null 2>&1 || true; done
        [[ $agent == no ]] || rm -rf "$(dirname "$LIMA_HOME")"
        rm -rf "$work"
    else
        echo "kept: VMs ${vms[*]} in LIMA_HOME ${LIMA_HOME:-$HOME/.lima}, RELIABURGER_HOME $home" >&2
    fi
}
trap cleanup EXIT

started=$(date -u +%Y-%m-%dT%H:%M:%SZ)
for vm in "${vms[@]}"; do
    limactl create --name "$vm" --tty=false "$template" >/dev/null
done
for vm in "${vms[@]}"; do limactl start "$vm" >"$work/lima-$vm.log" 2>&1 & done
wait

# The agent playbook's user-data, as a second cloud-init instance: a seed
# with a new instance-id, the only datasource cloud-init may read, and a
# reboot. Lima's network config stays as it is, as a provider's would.
seed_agent_cloud_init() {
    local vm=$1 before now
    before=$(limactl shell "$vm" cat /proc/sys/kernel/random/boot_id)
    limactl copy "$work/user-data" "$vm:/tmp/agent-user-data"
    limactl shell "$vm" sudo bash -c 'set -e
        mkdir -p /var/lib/cloud/seed/nocloud
        install -m 0600 /tmp/agent-user-data /var/lib/cloud/seed/nocloud/user-data
        printf "instance-id: agent-%s\nlocal-hostname: %s\n" "$1" "$(hostname)" \
            >/var/lib/cloud/seed/nocloud/meta-data
        printf "datasource_list: [ NoCloud ]\ndatasource:\n  NoCloud:\n    fs_label: rb-no-such-label\nnetwork:\n  config: disabled\n" \
            >/etc/cloud/cloud.cfg.d/90-agent-qualify.cfg
        rm -f /var/lib/cloud/instance/obj.pkl
        (sleep 1; systemctl reboot) >/dev/null 2>&1 &' _ "$run"
    for _ in $(seq 1 100); do
        sleep 3
        now=$(limactl shell "$vm" cat /proc/sys/kernel/random/boot_id 2>/dev/null) || continue
        [[ $now == "$before" ]] || return 0
    done
    return 1
}

# Wait for ssh to `login` on a Lima port, up to five minutes.
wait_for_login() {
    local port=$1
    for _ in $(seq 1 100); do
        harness_ssh -o BatchMode=yes -o ConnectTimeout=5 -p "$port" "$login@127.0.0.1" true 2>/dev/null && return 0
        sleep 3
    done
    return 1
}

if [[ $agent == yes ]]; then
    seeding=()
    for vm in "${vms[@]}"; do
        seed_agent_cloud_init "$vm" >"$work/seed-$vm.log" 2>&1 &
        seeding+=("$!")
    done
    seeded=yes
    for job in "${seeding[@]}"; do wait "$job" || seeded=no; done
    if [[ $seeded == yes ]]; then
        pass "agent-cloud-init seeded" "each VM rebooted into a cloud-init instance whose only user-data is the manual's block"
    else
        fail "agent-cloud-init seeded" "a VM didn't come back from its reboot; see seed-*.log in $work"
    fi
fi

# On the Mac Studio (macOS 27.2, Ubuntu 24.04 guests) some VMs boot with
# systemd-logind spinning on epoll without reading, so every later ssh login
# hangs in pam_systemd and drops (5 November 2026, 2 of 8 VMs). That's the
# guest, not relish: replace a spinning logind and say so in the record.
# limactl shell rides Lima's existing control connection, so it still gets in.
guest_notes=()
for vm in "${vms[@]}"; do
    # CPU ticks logind used over two seconds; 100 a second is one whole core.
    used=$(limactl shell "$vm" bash -c 'p=$(pidof systemd-logind) || exit 0
        a=$(awk "{print \$14+\$15}" /proc/$p/stat); sleep 2
        b=$(awk "{print \$14+\$15}" /proc/$p/stat); echo $((b - a))' 2>/dev/null || echo 0)
    if [[ ${used:-0} -gt 150 ]]; then
        limactl shell "$vm" bash -c 'sudo kill -9 "$(pidof systemd-logind)"; sleep 2
            sudo systemctl start systemd-logind' >/dev/null 2>&1 || true
        guest_notes+=("$vm: systemd-logind was spinning ($used of 200 ticks in 2 s); the harness replaced it before setup")
    fi
done

# Before setup, the harness waits until each machine takes a login after its
# reboot, without recording a key: setup must meet every machine first.
if [[ $agent == yes && $failed == no ]]; then
    for vm in "${vms[@]}"; do
        wait_for_login "$(limactl list --format '{{.SSHLocalPort}}' "$vm")" ||
            fail "login" "$vm never took a login as $login"
    done
fi

targets=()
addresses=()
for vm in "${vms[@]}"; do
    port=$(limactl list --format '{{.SSHLocalPort}}' "$vm")
    target=$login@127.0.0.1:$port
    targets+=("$target")
    addresses+=("$(harness_ssh -p "$port" "$login@127.0.0.1" \
        "ip -4 -o addr show scope global | awk 'NR == 1 { split(\$4, a, \"/\"); print a[1] }'")")
done
joined_targets=$(IFS=,; echo "${targets[*]}")
joined_addresses=$(IFS=,; echo "${addresses[*]}")
setup=("$relish" setup --ssh "$joined_targets" --advertise "$joined_addresses"
    ${setup_options[@]+"${setup_options[@]}"})
[[ $agent == no ]] || setup+=(-o json)
# Fingerprints of the machine's host key as its console shows them, read
# through Lima rather than ssh: `SHA256:... (ED25519)`, one a line.
console_fingerprint() {
    limactl shell "$1" ssh-keygen -lf /etc/ssh/ssh_host_ed25519_key.pub |
        awk '{ print $2 " " $NF }'
}

# 0. Without --accept-new-host-keys, a machine this computer has never met
# stops setup at once: its own code, exit 4, a hint naming the flag, and
# nothing on any machine.
if [[ $agent == yes && $failed == no ]]; then
    status=0
    RELIABURGER_HOME=$work/first "${setup[@]}" >"$work/unknown.json" 2>"$work/unknown.log" || status=$?
    verdict=$(python3 -c 'import json, sys
envelope = json.load(open(sys.argv[1]))
error = envelope.get("error") or {}
print(error.get("code"), "--accept-new-host-keys" in error.get("message", "") + error.get("hint", ""))' \
        "$work/unknown.json" 2>&1 || true)
    touched=no
    for vm in "${vms[@]}"; do
        limactl shell "$vm" test -e /etc/reliaburger && touched=yes
    done
    if [[ $status == 4 && $verdict == "host_key_unknown True" && $touched == no && ! -s $work/known_hosts ]]; then
        pass "a new host key, without the flag" "exit 4, error.code host_key_unknown, the hint names --accept-new-host-keys, no machine touched and no key recorded"
    else
        fail "a new host key, without the flag" "exit $status, $verdict, touched $touched"
    fi
fi
[[ $agent == no ]] || setup+=(--accept-new-host-keys)

bun_pid() {
    local port=${1##*:}
    ssh -p "$port" "$login@127.0.0.1" 'systemctl show -p MainPID --value reliaburger'
}

# 1. Setup. With -o json the relish.agent envelope alone goes to stdout, with
# the report's facts as data, and progress to stderr.
: >"$work/setup.log"
if [[ $failed == yes ]]; then
    fail "setup --ssh" "not run: the machines weren't ready"
elif [[ $agent == yes ]]; then
    if RELIABURGER_HOME=$home "${setup[@]}" >"$work/setup.json" 2>"$work/setup.log"; then
        pass "setup --ssh -o json" "exit 0, in $(python3 "$here/agent_setup.py" get "$work/setup.json" seconds 2>/dev/null || echo '?') s"
        if problems=$(python3 "$here/agent_setup.py" check "$work/setup.json" --kind servers 2>&1); then
            pass "the JSON report" "one relish.agent/v2 envelope on stdout (command setup ssh, ok true), data with nodes (each with ssh), api, app, context, back_up, root_backup and teardown {kind: command, run: setup --ssh ... --remove --yes}, next (each with read_only) and warnings"
        else
            fail "the JSON report" "$(tr '\n' ';' <<<"$problems")"
        fi
        mismatched=()
        for index in "${!vms[@]}"; do
            console=$(console_fingerprint "${vms[$index]}")
            reported=$(python3 -c 'import json, sys
node = json.load(open(sys.argv[1]))["data"]["nodes"][int(sys.argv[2])]
key = node.get("host_key") or {}
print(key.get("newly_accepted"), *key.get("fingerprints", []), sep="\n")' "$work/setup.json" "$index")
            if [[ $(head -1 <<<"$reported") != True ]] || ! grep -qxF "$console" <<<"$reported"; then
                mismatched+=("node $((index + 1)): console $console, report $(tr '\n' ' ' <<<"$reported")")
            fi
        done
        if [[ ${#mismatched[@]} -eq 0 ]]; then
            pass "host keys" "every node's host_key is newly_accepted and lists the ED25519 fingerprint its own /etc/ssh shows (read through Lima, as from a console)"
        else
            fail "host keys" "${mismatched[*]}"
        fi
    else
        fail "setup --ssh -o json" "exit $?; see the log below"
    fi
elif RELIABURGER_HOME=$home "${setup[@]}" >"$work/setup.log" 2>&1; then
    pass "setup --ssh" "$(grep -m1 'ready in' "$work/setup.log" || echo finished)"
else
    fail "setup --ssh" "exit $?; see the log below"
fi

# 1b. The playbook's own checks, from this computer, once setup has recorded
# the host keys: cloud-init done, then the user logs in by key without a
# prompt and runs sudo without a password.
if [[ $agent == yes && $failed == no ]]; then
    waits=()
    logins=()
    for vm in "${vms[@]}"; do
        port=$(limactl list --format '{{.SSHLocalPort}}' "$vm")
        status=0
        output=$(ssh -o BatchMode=yes -p "$port" "$login@127.0.0.1" cloud-init status --wait 2>&1) || status=$?
        # 2: finished, with only warnings.
        if [[ ($status == 0 || $status == 2) && $output == *"status: done"* ]]; then
            waits+=("$vm: exit $status")
        else
            fail "cloud-init status --wait" "$vm: exit $status, ${output:-no ssh login as $login}"
        fi
        if [[ $(ssh -o BatchMode=yes -p "$port" "$login@127.0.0.1" 'sudo -n true && id -un' 2>&1) == "$login" ]]; then
            logins+=("$vm")
        else
            fail "key login and sudo" "$vm: $login can't log in with BatchMode or can't sudo without a password"
        fi
    done
    if [[ ${#waits[@]} -eq $machines ]]; then
        pass "cloud-init status --wait" "status: done on every VM (${waits[*]})"
    fi
    if [[ ${#logins[@]} -eq $machines ]]; then
        pass "key login and sudo" "$login logs in by key with BatchMode and runs sudo -n on every VM"
    fi
fi

# 2. Status and diagnosis.
if [[ $failed == no ]]; then
    status=$(RELIABURGER_HOME=$home "$relish" status 2>&1 || true)
    if grep -q "$voters/$voters voters" <<<"$status"; then
        pass "relish status" "$(grep -m1 '^council' <<<"$status")"
    else
        fail "relish status" "$(head -3 <<<"$status" | tr '\n' ' ')"
    fi
    wtf=$(RELIABURGER_HOME=$home "$relish" wtf 2>&1 || true)
    summary=$(grep -m1 '^Summary:' <<<"$wtf" || echo "no summary")
    if grep -q '^Summary: 0 critical' <<<"$wtf"; then
        pass "relish wtf" "$summary"
    else
        fail "relish wtf" "$summary"
    fi
fi

# 2b. Every node keeps running. Past seven machines a node has no council
# seat and reads the leader's security view; before #1477 its API never
# opened and its Bun restarted every 30 s.
if [[ $failed == no ]]; then
    pids=()
    for target in "${targets[@]}"; do pids+=("$(bun_pid "$target")"); done
    sleep 180
    unsettled=()
    for index in "${!targets[@]}"; do
        port=${targets[$index]##*:}
        restarts=$(ssh -p "$port" "$login@127.0.0.1" 'systemctl show -p NRestarts --value reliaburger')
        listening=$(ssh -p "$port" "$login@127.0.0.1" 'sudo ss -ltnH "sport = :9117" | wc -l')
        if [[ $(bun_pid "${targets[$index]}") != "${pids[$index]}" || $restarts != 0 || $listening -lt 1 ]]; then
            unsettled+=("node $((index + 1)): restarts $restarts, listeners $listening")
        fi
    done
    if [[ ${#unsettled[@]} -eq 0 ]]; then
        pass "every node settled" "$machines Buns kept their pids for 3 minutes, with no restarts and the API listening"
    else
        fail "every node settled" "${unsettled[*]}"
    fi
fi

# 3. The same command resumes without restarting anything.
if [[ $failed == no ]]; then
    before=$(bun_pid "${targets[0]}")
    if RELIABURGER_HOME=$home "${setup[@]}" >"$work/resume.log" 2>&1; then
        after=$(bun_pid "${targets[0]}")
        if [[ $before == "$after" ]]; then
            pass "setup again" "$(grep -m1 'ready in' "$work/resume.log" || echo finished); node 1's Bun kept pid $before"
        else
            fail "setup again" "node 1's Bun restarted: pid $before became $after"
        fi
    else
        fail "setup again" "exit $?"
    fi
fi

# 4. Another operator is refused before anything is written.
if [[ $failed == no ]]; then
    before=$(bun_pid "${targets[0]}")
    mkdir -p "$work/other"
    if RELIABURGER_HOME=$work/other "${setup[@]}" >"$work/other.log" 2>&1; then
        fail "a second operator" "setup succeeded on machines another cluster holds"
    elif grep -q "refusing to overwrite a machine" "$work/other.log" &&
        [[ $(bun_pid "${targets[0]}") == "$before" ]]; then
        pass "a second operator" "refused at the machine checks; node 1's Bun kept pid $before"
    else
        fail "a second operator" "$(tail -3 "$work/other.log" | tr '\n' ' ')"
    fi
fi

# 3b. A key that changed since setup recorded it is refused, with the flag
# too, and the recorded one stays. Then node 1 gets its own keys back. And
# the removal, from a computer that has recorded no key, refuses with
# host_key_unknown rather than calling the machine unreachable.
if [[ $agent == yes && $failed == no ]]; then
    recorded=$(cat "$work/known_hosts")
    limactl shell "${vms[0]}" sudo bash -c 'set -e
        mkdir -p /root/rb-host-keys
        cp -a /etc/ssh/ssh_host_* /root/rb-host-keys/
        rm -f /etc/ssh/ssh_host_*
        ssh-keygen -A >/dev/null
        systemctl restart ssh' >"$work/rekey.log" 2>&1
    status=0
    RELIABURGER_HOME=$home "${setup[@]}" >"$work/changed.json" 2>"$work/changed.log" || status=$?
    code=$(python3 -c 'import json, sys; print((json.load(open(sys.argv[1])).get("error") or {}).get("code"))' \
        "$work/changed.json" 2>&1 || true)
    limactl shell "${vms[0]}" sudo bash -c 'set -e
        rm -f /etc/ssh/ssh_host_*
        cp -a /root/rb-host-keys/* /etc/ssh/
        rm -rf /root/rb-host-keys
        systemctl restart ssh' >>"$work/rekey.log" 2>&1
    if [[ $status == 4 && $code == host_key_changed && $(cat "$work/known_hosts") == "$recorded" ]]; then
        pass "a changed host key" "node 1 with new host keys: setup with --accept-new-host-keys exits 4 with host_key_changed, and known_hosts is unchanged"
    else
        fail "a changed host key" "exit $status, code $code; see changed.log in $work"
    fi
    if ssh -o BatchMode=yes -p "${targets[0]##*:}" "$login@127.0.0.1" true; then
        pass "node 1's keys back" "plain ssh logs in again with the recorded key"
    else
        fail "node 1's keys back" "ssh to node 1 still fails after restoring its keys; see rekey.log in $work"
    fi
    status=0
    : >"$work/empty_known_hosts"
    teardown=$(python3 "$here/agent_setup.py" get "$work/setup.json" teardown.run)
    RB_QUALIFY_KNOWN_HOSTS=$work/empty_known_hosts PATH=$(dirname "$relish"):$PATH RELIABURGER_HOME=$home \
        bash -c "${teardown% --yes} -o json" >"$work/remove-unknown.json" 2>/dev/null </dev/null || status=$?
    code=$(python3 -c 'import json, sys; print((json.load(open(sys.argv[1])).get("error") or {}).get("code"))' \
        "$work/remove-unknown.json" 2>&1 || true)
    if [[ $status == 4 && $code == host_key_unknown ]]; then
        pass "the removal meets an unknown key" "\`${teardown% --yes} -o json\` with no key recorded: exit 4, host_key_unknown, nothing removed"
    else
        fail "the removal meets an unknown key" "exit $status, code $code"
    fi
fi

# 5. The agent has its human run each `next` command, and open the app.
if [[ $agent == yes && $failed == no ]]; then
    : >"$work/next.log"
    while IFS= read -r command; do
        printf '$ %s\n' "$command" >>"$work/next.log"
        status=0
        PATH=$(dirname "$relish"):$PATH RELIABURGER_HOME=$home bash -c "$command" >>"$work/next.log" 2>&1 </dev/null ||
            status=$?
        if [[ $status == 0 ]]; then
            pass "next: \`$command\`" "exit 0"
        else
            fail "next: \`$command\`" "exit $status; see the next commands below"
        fi
    done < <(python3 "$here/agent_setup.py" next "$work/setup.json")
    app=$(python3 "$here/agent_setup.py" get "$work/setup.json" app)
    answered=no
    for _ in $(seq 1 20); do
        if curl -fsS --max-time 10 "$app" >"$work/app.txt" 2>&1; then answered=yes; break; fi
        sleep 3
    done
    if [[ $answered == yes ]]; then
        pass "app answers" "\`curl $app\`: $(head -c 120 "$work/app.txt" | tr '\n' ' ')"
    else
        fail "app answers" "\`curl $app\`: $(tail -1 "$work/app.txt")"
    fi
fi

# 6. The report's teardown: one command, run as the agent would have its
# human run it. Then nothing of the cluster may be left on any machine, at
# once and after a reboot, and a second run must find nothing to do.
what_is_left() {
    local port=$1
    ssh -p "$port" "$login@127.0.0.1" 'left=
        [ -z "$(systemctl list-unit-files --no-legend reliaburger.service)" ] || left="$left unit"
        systemctl is-active -q reliaburger.service && left="$left bun-running"
        for path in /etc/reliaburger /var/lib/reliaburger /usr/local/bin/bun /usr/local/bin/relish; do
            sudo test -e "$path" -o -L "$path" && left="$left $path"
        done
        sudo nft list tables 2>/dev/null | grep -q reliaburger && left="$left nft-tables"
        sudo sh -c "ls -d /sys/fs/bpf/reliaburger-*" >/dev/null 2>&1 && left="$left ebpf-pins"
        [ -d /sys/fs/cgroup/reliaburger ] && left="$left cgroup"
        echo $left'
}
check_clean() {
    local when=$1 dirty=()
    for target in "${targets[@]}"; do
        left=$(what_is_left "${target##*:}" 2>&1) || left="ssh failed: $left"
        [[ -z $left ]] || dirty+=("$target: $left")
    done
    if [[ ${#dirty[@]} -eq 0 ]]; then
        pass "nothing left $when" "no unit, Bun, /etc/reliaburger, /var/lib/reliaburger, binaries, reliaburger nftables table, eBPF pin or cgroup on any of the $machines machines"
    else
        fail "nothing left $when" "${dirty[*]}"
    fi
}
if [[ $agent == yes && $failed == no ]]; then
    teardown=$(python3 "$here/agent_setup.py" get "$work/setup.json" teardown.run)
    : >"$work/removal.log"
    printf '$ %s -o json\n' "$teardown" >>"$work/removal.log"
    status=0
    PATH=$(dirname "$relish"):$PATH RELIABURGER_HOME=$home bash -c "$teardown -o json" \
        >"$work/remove.json" 2>>"$work/removal.log" </dev/null || status=$?
    cat "$work/remove.json" >>"$work/removal.log"
    if [[ $status == 0 ]] &&
        problems=$(python3 "$here/agent_setup.py" removed "$work/remove.json" --machines "$machines" --expect removed 2>&1) &&
        [[ ! -e $home/clusters/servers/state.json && ! -e $home/context.json ]]; then
        pass "teardown: \`$teardown\`" "exit 0; every machine removed, and this machine's state and context for the cluster deleted"
    else
        fail "teardown: \`$teardown\`" "exit $status; $(tr '\n' ';' <<<"${problems:-state or context left in $home}")"
    fi
    check_clean "after the teardown"

    boots=()
    for target in "${targets[@]}"; do
        boots+=("$(ssh -p "${target##*:}" "$login@127.0.0.1" cat /proc/sys/kernel/random/boot_id)")
        ssh -p "${target##*:}" "$login@127.0.0.1" 'sudo systemd-run --on-active=1 systemctl reboot' >/dev/null 2>&1 || true
    done
    rebooted=0
    for index in "${!targets[@]}"; do
        port=${targets[$index]##*:}
        for _ in $(seq 1 100); do
            sleep 3
            now=$(ssh -o ConnectTimeout=5 -p "$port" "$login@127.0.0.1" cat /proc/sys/kernel/random/boot_id 2>/dev/null) || continue
            if [[ $now != "${boots[$index]}" ]]; then rebooted=$((rebooted + 1)); break; fi
        done
    done
    if [[ $rebooted == "$machines" ]]; then
        check_clean "after a reboot"
    else
        fail "nothing left after a reboot" "only $rebooted of $machines machines came back from the reboot"
    fi

    status=0
    printf '\n$ %s -o json\n' "$teardown" >>"$work/removal.log"
    PATH=$(dirname "$relish"):$PATH RELIABURGER_HOME=$home bash -c "$teardown -o json" \
        >"$work/remove-again.json" 2>>"$work/removal.log" </dev/null || status=$?
    cat "$work/remove-again.json" >>"$work/removal.log"
    if [[ $status == 0 ]] &&
        problems=$(python3 "$here/agent_setup.py" removed "$work/remove-again.json" --machines "$machines" --expect clean 2>&1); then
        pass "teardown again" "exit 0; every machine already clean, and no state for the cluster here"
    else
        fail "teardown again" "exit $status; $(tr '\n' ';' <<<"${problems:-}")"
    fi
fi

finished=$(date -u +%Y-%m-%dT%H:%M:%SZ)
verdict=PASS
[[ $failed == no ]] || verdict=FAIL
{
    printf '# relish setup --ssh: %s\n\n' "$verdict"
    printf '%s to %s. %s disposable Lima VMs from `scripts/release/ssh-setup-vm.yaml`, built into a cluster by `scripts/release/qualify-ssh-setup.sh`.\n\n' "$started" "$finished" "$machines"
    printf '| | |\n|---|---|\n'
    printf '| relish | `%s` |\n' "$("$relish" --version)"
    [[ -z $base_url ]] || printf '| Candidate | `%s/candidate.json`, SHA-256 `%s` |\n' "$base_url" "$candidate_digest"
    printf '| Host | %s |\n' "$(sw_vers -productName 2>/dev/null || uname -s) $(sw_vers -productVersion 2>/dev/null || uname -r), $(uname -m)"
    printf '| Lima | %s |\n' "$(limactl --version)"
    printf '| Guests | Ubuntu %s |\n' "$ubuntu"
    printf '| Setup options | `%s` |\n' "${setup_options[*]:-none}"
    if [[ $agent == yes ]]; then
        printf '| Machines | the manual'"'"'s `agent-cloud-init` block as user-data; user `%s`, with a throwaway ed25519 key |\n' "$login"
    fi
    printf '\n'

    printf '| Step | Result | Detail |\n|---|---|---|\n'
    printf '%s\n' "${results[@]}"
    if [[ ${#guest_notes[@]} -gt 0 ]]; then
        printf '\n## Guest repairs\n\n'
        printf -- '- %s\n' "${guest_notes[@]}"
    fi
    if [[ $agent == yes ]]; then
        printf '\n## User-data\n\nThe manual'"'"'s block, with the throwaway key in place of the placeholder:\n\n```yaml\n'
        cat "$work/user-data"
        printf '```\n'
    fi
    printf '\n## Setup\n\n```\n'
    sed 's/[[:cntrl:]]\[[0-9;]*m//g' "$work/setup.log"
    printf '```\n'
    if [[ -s $work/setup.json ]]; then
        printf '\n## setup -o json (stdout)\n\n```json\n'
        cat "$work/setup.json"
        printf '```\n'
    fi
    if [[ -s $work/next.log ]]; then
        printf '\n## The next commands\n\n```\n'
        sed 's/[[:cntrl:]]\[[0-9;]*m//g' "$work/next.log"
        printf '```\n'
    fi
    if [[ -s ${work}/removal.log ]]; then
        printf '\n## The teardown\n\n```\n'
        cat "$work/removal.log"
        printf '```\n'
    fi
    if [[ -n ${wtf:-} ]]; then
        printf '\n## relish wtf\n\n```\n%s\n```\n' "$wtf"
    fi
} >"$record"
echo "record: $record"
[[ $failed == no ]]
