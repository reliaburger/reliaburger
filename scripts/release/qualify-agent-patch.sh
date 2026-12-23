#!/usr/bin/env bash
# The Markdown record quotes values in backticks, inside single-quoted formats.
# shellcheck disable=SC2016
#
# "Proving a fix on a throwaway cluster", against a release candidate: the
# seven `relish agent patch` commands the manual's agent chapter gives, run
# with the candidate's relish as an agent would run them, with `-o json`:
#
#   1. `init` extracts the candidate's source into a workspace;
#   2. `apply` takes a canned one-line diff (agent_patch.py diff): Bun logs a
#      marker unique to this run just after it starts its diagnostics;
#   3. `test` runs the portable tests whose name holds --test-filter, and
#      `data.ok` must be true with at least one test passed;
#   4. `build` compiles relish for this machine and bun and a Linux relish
#      for the nodes, and bun must be among them;
#   5. `try` boots a one-node throwaway cluster from those binaries, which
#      must be ready, and its Bun must have logged the marker;
#   6. `diff` must carry the marker;
#   7. `destroy` must remove the throwaway cluster: its home and VMs gone.
#
# The build is a full Rust build (on macOS, bun's in a Lima build VM), so it
# needs a quiet host: no soak, benchmark or gate tier beside it, and it says
# so with --quiet-host. The build VM `patch build` makes is named
# reliaburger-test, which in the default LIMA_HOME is the shared development
# VM, so the lane gives it a LIMA_HOME of its own and deletes that VM after.
# The workspace sits under $HOME, where the build VM can see it.
#
# Usage:
#   qualify-agent-patch.sh --quiet-host --record FILE
#                          (--relish PATH | --base-url URL [--qualified-digest SHA])
#                          [--test-filter NAME] [--stop-after STEP] [--keep]
#
#   --relish PATH           the candidate's relish for this machine
#   --base-url URL          or fetch it, checked against candidate.json
#   --test-filter NAME      what `patch test` runs (default: one test of the
#                           diagnostics writer the change sits beside)
#   --stop-after STEP       init, apply, test, build or try: stop there, for
#                           trying the lane out; the record says PARTIAL
#
# Exits 0 when every step passed (or a --stop-after run passed what it ran),
# 1 when one failed and 2 on a usage error.
set -euo pipefail

usage() {
    echo "usage: $0 --quiet-host --record FILE (--relish PATH | --base-url URL [--qualified-digest SHA]) [--test-filter NAME] [--stop-after STEP] [--keep]" >&2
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
quiet=no
keep=no
stop_after=
test_filter=lines_reach_their_streams_in_order
while [[ $# -gt 0 ]]; do
    case $1 in
        --relish) [[ $# -ge 2 ]] || usage; relish=$2; shift 2 ;;
        --base-url) [[ $# -ge 2 ]] || usage; base_url=${2%/}; shift 2 ;;
        --qualified-digest) [[ $# -ge 2 ]] || usage; qualified_digest=$2; shift 2 ;;
        --record) [[ $# -ge 2 ]] || usage; record=$2; shift 2 ;;
        --test-filter) [[ $# -ge 2 ]] || usage; test_filter=$2; shift 2 ;;
        --stop-after) [[ $# -ge 2 ]] || usage; stop_after=$2; shift 2 ;;
        --quiet-host) quiet=yes; shift ;;
        --keep) keep=yes; shift ;;
        -h | --help) sed -n '2,/^set -euo/p' "$0" | sed '$d; s/^# \{0,1\}//'; exit 0 ;;
        *) usage ;;
    esac
done
[[ $quiet == yes ]] || refuse "the lane runs a full Rust build; run it on a quiet host and pass --quiet-host"
[[ -n $record ]] || usage
[[ -n $relish || -n $base_url ]] || usage
[[ -z $relish || -z $base_url ]] || refuse "--relish or --base-url, not both"
[[ ! -e $record ]] || refuse "$record already exists; records are never overwritten"
[[ -d $(dirname "$record") ]] || refuse "no directory $(dirname "$record") for the record"
[[ -z $qualified_digest || $qualified_digest =~ ^[0-9a-f]{64}$ ]] ||
    refuse "--qualified-digest must be a SHA-256 in lowercase hex"
case $stop_after in '' | init | apply | test | build | try) ;; *) refuse "--stop-after takes init, apply, test, build or try" ;; esac
[[ -z $relish || -x $relish ]] || refuse "$relish isn't an executable relish"
[[ -z $base_url || $base_url == https://* ]] || refuse "the base URL must be HTTPS"

here=$(cd "$(dirname "$0")" && pwd)
run=$(od -An -N4 -tx1 /dev/urandom | tr -d ' \n')
marker=rb-agent-patch-$run
work=$(mktemp -d "$HOME/.rb-agent-patch.XXXXXX")
workspace=$work/fix
# A short path: Lima's control sockets must fit in 104 bytes.
lima_home=$(mktemp -d /tmp/rbap.XXXXXX)/lima
mkdir -p "$lima_home"
export LIMA_HOME=$lima_home

results=()
failed=no
candidate_digest=
pass() { results+=("| $1 | PASS | $2 |"); echo "PASS: $1"; }
fail() { results+=("| $1 | FAIL | $2 |"); echo "FAIL: $1: $2" >&2; failed=yes; }

cleanup() {
    local status=$?
    # The try cluster, if destroy didn't get to it.
    if [[ -f $workspace/.reliaburger-patch/state.json ]]; then
        "$relish" agent patch destroy "$workspace" -o json >/dev/null 2>&1 || true
    fi
    if [[ $keep == no && $failed == no && $status == 0 ]]; then
        LIMA_HOME=$lima_home limactl delete --force reliaburger-test >/dev/null 2>&1 || true
        rm -rf "$(dirname "$lima_home")" "$work"
    else
        echo "kept: workspace $workspace, build VM reliaburger-test in LIMA_HOME $lima_home" >&2
    fi
}
trap cleanup EXIT
trap 'exit 1' INT TERM

if [[ -n $base_url ]]; then
    case $(uname -s)-$(uname -m) in
        Darwin-arm64) asset="relish-macos-aarch64" ;;
        Linux-x86_64) asset="relish-linux-x86_64" ;;
        Linux-aarch64) asset="relish-linux-aarch64" ;;
        *) refuse "no relish in a release for $(uname -s) $(uname -m)" ;;
    esac
    curl -fsSL --retry 3 -o "$work/candidate.json" "$base_url/candidate.json"
    candidate_digest=$(shasum -a 256 "$work/candidate.json" | awk '{print $1}')
    [[ -z $qualified_digest || $candidate_digest == "$qualified_digest" ]] ||
        refuse "candidate.json has SHA-256 $candidate_digest, not the qualified $qualified_digest"
    curl -fsSL --retry 3 -o "$work/relish" "$base_url/$asset"
    chmod 755 "$work/relish"
    python3 "$here/process_runtime.py" verify "$work/candidate.json" "$asset" "$work/relish" ||
        refuse "the downloaded $asset isn't the candidate's"
    relish=$work/relish
fi
relish=$(cd "$(dirname "$relish")" && pwd)/$(basename "$relish")
started=$(date -u +%Y-%m-%dT%H:%M:%SZ)
echo "relish: $("$relish" --version); workspace: $workspace; LIMA_HOME: $lima_home"

# One `relish agent patch` command: its answer must pass agent_patch.py check.
patch_step() {
    local step=$1 began=$SECONDS status=0
    shift
    "$relish" agent patch "$step" "$@" -o json >"$work/$step.json" 2>"$work/$step.err" || status=$?
    if problems=$(python3 "$here/agent_patch.py" check "$step" "$work/$step.json" "$marker"); then
        pass "patch $step" "exit $status, $((SECONDS - began)) s"
        return 0
    fi
    fail "patch $step" "exit $status: $(tr '\n' ' ' <<<"$problems")$(tail -2 "$work/$step.err" | tr '\n' ' ' | tr '|' '/')"
    return 1
}
stopped() { [[ $failed == yes || $stop_after == "$1" ]]; }

patch_step init "$workspace" || true
if ! stopped init; then
    python3 "$here/agent_patch.py" diff "$workspace/src/bin/bun.rs" src/bin/bun.rs "$marker" >"$work/fix.diff"
    patch_step apply "$workspace" "@$work/fix.diff" || true
fi
if ! stopped init && ! stopped apply; then
    patch_step test "$workspace" "$test_filter" || true
fi
if ! stopped init && ! stopped apply && ! stopped test; then
    patch_step build "$workspace" || true
fi
if ! stopped init && ! stopped apply && ! stopped test && ! stopped build; then
    if patch_step try "$workspace"; then
        home=$(python3 "$here/agent_patch.py" get "$work/try.json" home)
        vm=$(LIMA_HOME=$home/lima limactl list --format '{{.Name}}' 2>/dev/null | head -1)
        if [[ -n $vm ]] && LIMA_HOME=$home/lima limactl shell "$vm" sudo journalctl -u reliaburger.service --no-pager \
            >"$work/bun.log" 2>&1 && grep -q "bun: $marker" "$work/bun.log"; then
            pass "the patched Bun runs" "the throwaway node $vm logged \`bun: $marker\`"
        else
            fail "the patched Bun runs" "no \`bun: $marker\` in the journal of ${vm:-a throwaway node}"
        fi
    fi
fi
if [[ -z $stop_after && $failed == no ]] || [[ $stop_after == apply && $failed == no ]]; then
    patch_step diff "$workspace" || true
fi
if [[ -z $stop_after ]] && [[ -n ${home:-} ]]; then
    if patch_step destroy "$workspace"; then
        if [[ ! -e $home ]]; then
            pass "nothing left" "the throwaway cluster's home $home and its VMs are gone"
        else
            fail "nothing left" "$home is still there"
        fi
    fi
fi

finished=$(date -u +%Y-%m-%dT%H:%M:%SZ)
verdict=PASS
[[ $failed == no ]] || verdict=FAIL
[[ $failed == yes || -z $stop_after ]] || verdict="PARTIAL (stopped after $stop_after)"
{
    printf '# Proving a fix on a throwaway cluster: %s\n\n' "$verdict"
    printf '%s to %s. `scripts/release/qualify-agent-patch.sh` ran the manual'"'"'s `relish agent patch` commands with the candidate'"'"'s relish.\n\n' "$started" "$finished"
    printf '| | |\n|---|---|\n'
    printf '| relish | `%s` |\n' "$("$relish" --version)"
    [[ -z $base_url ]] || printf '| Candidate | `%s/candidate.json`, SHA-256 `%s` |\n' "$base_url" "$candidate_digest"
    printf '| Host | %s, %s |\n' "$(sw_vers -productName 2>/dev/null || uname -s) $(sw_vers -productVersion 2>/dev/null || uname -r)" "$(uname -m)"
    printf '| Test filter | `%s` |\n' "$test_filter"
    printf '| Marker | `bun: %s` |\n\n' "$marker"
    printf '| Step | Result | Detail |\n|---|---|---|\n'
    printf '%s\n' "${results[@]}"
    printf '\n## The change\n\n```diff\n'
    cat "$work/fix.diff" 2>/dev/null || printf 'not made\n'
    printf '```\n'
    for step in init apply test build try diff destroy; do
        [[ -s $work/$step.json ]] || continue
        printf '\n## patch %s -o json\n\n```json\n' "$step"
        python3 -c 'import json, sys
answer = json.load(open(sys.argv[1]))
data = answer.get("data") or {}
for bulky in ("log", "cargo_output", "diff"):
    if isinstance(data.get(bulky), str) and len(data[bulky]) > 4000:
        data[bulky] = data[bulky][:4000] + "\n[cut]"
print(json.dumps(answer, indent=1))' "$work/$step.json" 2>/dev/null || head -c 8000 "$work/$step.json"
        printf '```\n'
    done
} >"$record"
echo "record: $record"
[[ $failed == no ]]
