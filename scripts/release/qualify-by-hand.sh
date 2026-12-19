#!/usr/bin/env bash
# The Markdown record quotes values in backticks, inside single-quoted formats.
# shellcheck disable=SC2016
#
# "Cluster built by hand on Linux", against a release candidate: three
# disposable Lima VMs (scripts/release/ssh-setup-vm.yaml, on one user-v2
# network), and docs/linux-servers.md typed into them step by step, the way
# a reader would. by_hand.py reads each command and config file out of the
# guide, so the gate runs the guide as it is, and a guide that has lost a
# step the lane types fails the lane by name.
#
#   1. §1 and §2 on every node: the packages, the BPF filesystem, the
#      candidate's bun and relish from BASE_URL (checked against its
#      SHA256SUMS by the guide, and against candidate.json here), the
#      directories and the memory setting;
#   2. §3 on node 1: relish init, node.toml, the systemd unit, the admin
#      token, then the listener opened;
#   3. §4: the master key and a join token to nodes 2 and 3, then each
#      enrols with relish join against the pinned root CA and starts Bun;
#   4. §6 and §7 from node 1 as the management host: nodes, council and
#      status, the hello app applied, and its page through the ingress of
#      every node;
#   5. then the checks the guide implies: three voters, `relish wtf` with
#      nothing critical, and one catalogue pulse (`relish test`, the groups
#      the soak's pulse runs that need no soak fixture).
#
# Every step must exit 0. The record lists what the lane did that the guide
# doesn't say (the deviations), and a transcript of every command it typed.
# The VMs are deleted afterwards unless --keep is given or a step failed, so
# the evidence survives; it never touches a VM it didn't make.
#
# Usage:
#   qualify-by-hand.sh --base-url URL --record FILE [--qualified-digest SHA]
#                      [--ubuntu 24.04|26.04] [--vm-prefix NAME] [--keep]
#
#   --base-url URL          the candidate's files: a staging pre-release's
#                           download URL, or a published release's
#   --qualified-digest SHA  require candidate.json to have this SHA-256
#   --record FILE           the Markdown record (never overwritten), for
#                           example docs/qualification/DATE-vX.Y.Z-by-hand.md
#   --vm-prefix NAME        the VMs' names, NAME-1 to NAME-3 (default
#                           rb-byhand-RANDOM)
#
# Exits 0 when every step passed, 1 when one failed and 2 on a usage error.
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
vm_prefix=rb-byhand-$(od -An -N3 -tx1 /dev/urandom | tr -d ' \n')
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
work=$(mktemp -d "${TMPDIR:-/tmp}/rb-byhand.XXXXXX")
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

started=$(date -u +%Y-%m-%dT%H:%M:%SZ)
bh_candidate "$base_url" "$qualified_digest" || refuse "the candidate couldn't be fetched or isn't the qualified one"
echo "candidate: $candidate_version ($candidate_commit), work: $work"
bh_create_vms
echo "VMs: ${vms[*]} at ${addresses[*]}"

# The pulse leases test namespaces, which a server install allows only once
# an operator opts in (the manual's chaos chapter).
cat >"$work/extra.toml" <<'EOF'
[testing]
safety_class = "development"
allowed_operations = ["read_diagnostics", "provision_isolated_workloads"]
EOF
python3 "$here/by_hand.py" render "$guide" "$work/steps" \
    --addresses "$(IFS=,; echo "${addresses[*]}")" --version "$candidate_version" --base-url "$base_url" \
    --extra-toml "$work/extra.toml"

bh_build "$work/steps" || true

if [[ $failed == no ]]; then
    bh_check_installed
    if bh_wait_voters 3 300; then
        pass "three voters" "$(grep -m1 'voters' "$work/status.txt" | tr -s ' ')"
    else
        fail "three voters" "$(head -3 "$work/status.txt" | tr '\n' ' ')"
    fi
    bh_wtf_clean "relish wtf" 180 || true
fi

pulse_exit='not run'
if [[ $failed == no ]]; then
    pulse_exit=0
    node_relish --output json test --profile full-runc --filter volumes,image-registry,workload-identity,ingress,deployments \
        --timeout 300s >"$work/pulse.json" 2>"$work/pulse.err" || pulse_exit=$?
    if [[ $pulse_exit == 0 ]]; then
        pass "catalogue pulse" "\`relish test --profile full-runc --filter volumes,image-registry,workload-identity,ingress,deployments\` exit 0"
    else
        fail "catalogue pulse" "relish test exit $pulse_exit: $(tail -3 "$work/pulse.err" | tr '\n' ' ' | tr '|' '/')"
    fi
fi

finished=$(date -u +%Y-%m-%dT%H:%M:%SZ)
verdict=PASS
[[ $failed == no ]] || verdict=FAIL
{
    printf '# A cluster built by hand: %s\n\n' "$verdict"
    printf '%s to %s. `scripts/release/qualify-by-hand.sh` typed `docs/linux-servers.md` into three disposable Lima VMs.\n\n' "$started" "$finished"
    printf '| | |\n|---|---|\n'
    printf '| Candidate | `%s/candidate.json`, SHA-256 `%s` |\n' "$base_url" "$candidate_digest"
    printf '| Version | %s (`%s`) |\n' "$candidate_version" "$candidate_commit"
    printf '| Guide | `docs/linux-servers.md` at `%s` |\n' "$(git -C "$here" log -1 --format=%h -- ../../docs/linux-servers.md 2>/dev/null || echo unknown)"
    printf '| Host | %s, %s |\n' "$(sw_vers -productName 2>/dev/null || uname -s) $(sw_vers -productVersion 2>/dev/null || uname -r)" "$(uname -m)"
    printf '| Lima | %s |\n' "$(limactl --version)"
    printf '| Guests | Ubuntu %s, %s |\n\n' "$ubuntu" "${addresses[*]:-none}"
    printf '| Step | Result | Detail |\n|---|---|---|\n'
    printf '%s\n' "${results[@]}"
    if [[ ${#guest_notes[@]} -gt 0 ]]; then
        printf '\n## Guest repairs\n\n'
        printf -- '- %s\n' "${guest_notes[@]}"
    fi
    printf '\n## Deviations from the guide\n\n'
    printf -- '- The example addresses 192.168.0.101 to .103 are the VMs'"'"' own; `operator_cidrs` keeps the guide'"'"'s example, as nothing outside the VMs calls the API.\n'
    printf -- '- §2.1 sets `VERSION` and `BASE_URL` to the candidate'"'"'s, and the lane also checks each installed binary against `candidate.json`.\n'
    printf -- '- §3.1 writes the root CA backup to `/root` and seals it with `--passphrase-file`, as the guide says to in a script.\n'
    printf -- '- §4.1 and §4.2 pipe over `ssh user@NODE`; the lane runs the two ends on the two VMs and joins them on the host, since the VMs hold no SSH keys for each other.\n'
    printf -- '- Before §3.4 mints the admin token, the lane waits for Bun'"'"'s API to answer on 127.0.0.1:9117: `systemctl status` calls Bun active before it listens, and the mint isn'"'"'t retried.\n'
    printf -- '- §5 (relish on a laptop) isn'"'"'t run: node 1 is the management host for §6 and §7, with §3.4'"'"'s environment.\n'
    printf -- '- The checks and the `relish` commands from §3.3 on (`systemctl status`, `relish status`, `nodes`, `council`, `apply`, `apps`, `inspect`, the curls) are retried every 5 s for up to 60 to 300 s, as a reader retries while the cluster comes up; the install, `relish init`, the token, the joins and the files never are.\n'
    printf -- '- Every node.toml also has a `[testing]` table, so the catalogue pulse may lease test namespaces:\n\n```toml\n'
    cat "$work/extra.toml"
    printf '```\n'
    if [[ -s $work/status.txt ]]; then printf '\n## relish status\n\n```\n%s\n```\n' "$(cat "$work/status.txt")"; fi
    if [[ -s $work/wtf.txt ]]; then printf '\n## relish wtf\n\n```\n%s\n```\n' "$(cat "$work/wtf.txt")"; fi
    if [[ -s $work/pulse.err ]]; then printf '\n## The pulse (stderr)\n\n```\n%s\n```\n' "$(tail -40 "$work/pulse.err")"; fi
    printf '\n## Transcript\n\nEvery step by_hand.py rendered from the guide, as typed.\n\n'
    cat "$work/steps/transcript.md" 2>/dev/null || printf 'No step ran.\n'
} >"$record"
echo "record: $record"
[[ $failed == no ]]
