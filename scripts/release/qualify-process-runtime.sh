#!/usr/bin/env bash
# shellcheck disable=SC2016  # backquotes in printf formats are Markdown
# The process-runtime lane (#2646): a release candidate's `bun --runtime
# process` on one Linux host with no VM and no container runtime, the way
# the manual's "From source, without containers" runs it.
#
# It fetches the candidate's bun and relish for this architecture, checks
# each against candidate.json, makes a one-node cluster with `relish init`
# (mTLS, as every cluster has) and starts Bun on the process runtime with an
# `allowed_binaries` list. Then, on that node:
#
#   - an `exec` app (python3's HTTP server) comes up healthy;
#   - killed, it's restarted;
#   - applied with a new command, it rolls to it;
#   - an app with an image is refused (#914);
#   - `relish test --profile process-grill` passes.
#
# It writes a Markdown record and the logs to the evidence directory. It
# needs sudo once, to put bun at /usr/local/bin/bun, where `relish test`'s
# workload cases run it from; it removes it again if it wasn't there.
#
# Usage:
#   scripts/release/qualify-process-runtime.sh [options]
#
#   --base-url URL          where the candidate's files are (default: the
#                           latest published release,
#                           https://github.com/reliaburger/reliaburger/releases/latest/download)
#   --qualified-digest SHA  require candidate.json to have this SHA-256
#   --evidence DIR          where the logs and record.md go (default: a fresh
#                           directory under /tmp)
set -euo pipefail

usage() { sed -n '3,/^set -euo/p' "$0" | sed '$d; s/^# \{0,1\}//'; }
fail() { printf 'process-runtime: %s\n' "$*" >&2; exit 1; }

here=$(cd "$(dirname "$0")" && pwd)
base_url=https://github.com/reliaburger/reliaburger/releases/latest/download
qualified_digest=
evidence=
while [ "$#" -gt 0 ]; do
    case $1 in
        --base-url) base_url=${2:-}; shift 2 ;;
        --qualified-digest) qualified_digest=${2:-}; shift 2 ;;
        --evidence) evidence=${2:-}; shift 2 ;;
        -h|--help) usage; exit 0 ;;
        *) usage >&2; fail "unknown argument: $1" ;;
    esac
done
[ "$(uname -s)" = Linux ] || fail 'the process runtime lane runs on Linux: the release ships bun for Linux only'
case $base_url in
    https://*[?#@\\[:space:]]*|https:///*) fail 'the base URL must be HTTPS without credentials, query or fragment' ;;
    https://?*) base_url=${base_url%/} ;;
    *) fail 'the base URL must be HTTPS' ;;
esac
if [ -n "$qualified_digest" ] && ! [[ $qualified_digest =~ ^[0-9a-f]{64}$ ]]; then
    fail '--qualified-digest must be a SHA-256 in lowercase hex'
fi
case $(uname -m) in
    x86_64) arch=x86_64 ;;
    aarch64|arm64) arch=aarch64 ;;
    *) fail "no release binaries for $(uname -m)" ;;
esac
python=/usr/bin/python3
[ -x "$python" ] || fail "the exec app runs $python, and there's none"
"$python" "$here/require_python.py"
for tool in curl sudo; do command -v "$tool" >/dev/null || fail "$tool is required"; done

[ -n "$evidence" ] || evidence=$(mktemp -d "${TMPDIR:-/tmp}/reliaburger-process-runtime.XXXXXX")
mkdir -p "$evidence"
work=$(mktemp -d /tmp/rbpr.XXXXXX)
bun=$work/bun
relish=$work/relish
config=$work/init/reliaburger.toml
bun_pid=
placed_bun=false
printf 'evidence: %s\nwork: %s\n' "$evidence" "$work"

stage=preparing
step_started=
result=FAIL
rows=
version=
commit=
candidate_digest=
test_summary='not run'

finish() {
    local status=$?
    trap - EXIT
    if [ "$status" = 0 ] && [ "$stage" = done ]; then
        result=PASS
    else
        rows+="| $stage | $(( $(date +%s) - ${step_started:-$(date +%s)} )) s | FAIL ($status) |"$'\n'
        tail -20 "$evidence/lane.log" >&2 || true
    fi
    if [ -n "$bun_pid" ]; then
        "$relish" delete web >/dev/null 2>&1 || true
        kill "$bun_pid" 2>/dev/null || true
        wait "$bun_pid" 2>/dev/null || true
    fi
    [ "$placed_bun" = true ] && sudo rm -f /usr/local/bin/bun
    pgrep -a -u "$(id -u)" -f "$work" > "$evidence/left-behind.txt" || true
    {
        printf '# Process runtime lane: %s\n\n' "${version:-unknown}"
        printf -- '- **Result:** %s%s\n' "$result" "$([ "$result" = PASS ] || printf ' (at: %s)' "$stage")"
        printf -- '- **Candidate:** `%s/candidate.json`, SHA-256 `%s`\n' "$base_url" "${candidate_digest:-unknown}"
        printf -- '- **Commit:** `%s`\n' "${commit:-unknown}"
        printf -- '- **Host:** %s, %s\n' "$(uname -srm)" "$(. /etc/os-release && printf '%s' "$PRETTY_NAME")"
        printf -- '- **Date:** %s\n\n' "$(date -u +%FT%TZ)"
        printf '| Step | Took | Result |\n|---|---|---|\n%s\n' "$rows"
        printf '`relish test --profile process-grill`: %s\n\n' "$test_summary"
        printf 'Processes the lane left behind: %s\n' "$([ -s "$evidence/left-behind.txt" ] && echo 'see left-behind.txt' || echo none)"
    } > "$evidence/record.md"
    cp "$work/bun.log" "$evidence/bun.log" 2>/dev/null || true
    cat "$evidence/record.md"
    rm -rf "$work"
    exit "$status"
}
trap finish EXIT

# One step: its name, then a command. It runs under errexit, not in a
# conditional, so the first failing command in it ends the lane; the EXIT
# trap then records the step as failed.
step() {
    local label=$1
    shift
    stage=$label
    step_started=$(date +%s)
    printf '\n== %s\n' "$label" | tee -a "$evidence/lane.log"
    "$@" >> "$evidence/lane.log" 2>&1
    rows+="| $label | $(( $(date +%s) - step_started )) s | pass |"$'\n'
}

# Poll a check for up to SECONDS; succeed as soon as it does.
within() {
    local seconds=$1 started
    shift
    started=$(date +%s)
    until "$@"; do
        [ $(( $(date +%s) - started )) -lt "$seconds" ] || { printf 'not within %s s: %s\n' "$seconds" "$*"; return 1; }
        sleep 1
    done
}

sha256() { sha256sum "$1" | awk '{print $1}'; }
web() { "$relish" apps web -o json | "$python" -c "import json,sys; i=json.load(sys.stdin)[0]; print(i['$1'])"; }
running() { [ "$(web state)" = running ]; }
restarted() { [ "$(web restart_count)" -ge 1 ] && running; }
serves() { [ "$(curl -fsS --max-time 2 http://127.0.0.1:18080/version 2>/dev/null)" = "$1" ]; }

fetch() {
    curl -fsSL --retry 3 -o "$work/candidate.json" "$base_url/candidate.json"
    candidate_digest=$(sha256 "$work/candidate.json")
    if [ -n "$qualified_digest" ] && [ "$candidate_digest" != "$qualified_digest" ]; then
        printf 'candidate.json has SHA-256 %s, not the qualified %s\n' "$candidate_digest" "$qualified_digest"
        return 1
    fi
    local identity
    identity=$("$python" "$here/process_runtime.py" identity "$work/candidate.json")
    read -r version commit <<<"$identity"
    for binary in bun relish; do
        curl -fsSL --retry 3 -o "$work/$binary" "$base_url/$binary-linux-$arch"
        chmod 755 "$work/$binary"
    done
    "$python" "$here/process_runtime.py" verify "$work/candidate.json" "bun-linux-$arch" "$bun"
    "$python" "$here/process_runtime.py" verify "$work/candidate.json" "relish-linux-$arch" "$relish"
    # candidate.json says `v0.3.5`; `relish --version` says `relish 0.3.5 (6c93075)`.
    "$relish" --version | tee /dev/stderr | grep -q "relish ${version#v} (${commit:0:7})"
}

place_bun() {
    if [ -e /usr/local/bin/bun ]; then
        cmp -s /usr/local/bin/bun "$bun" || { echo '/usr/local/bin/bun exists and is another bun'; return 1; }
    else
        sudo install -m 755 "$bun" /usr/local/bin/bun
        placed_bun=true
    fi
}

make_cluster() {
    printf 'lane passphrase %s\n' "$RANDOM$RANDOM" > "$work/passphrase"
    (cd "$work" && "$relish" init init --node-id gate-1 --root-backup "$work/root-backup.age" \
        --passphrase-file "$work/passphrase")
    "$python" "$here/process_runtime.py" config "$config" "$work" "$python"
    export RELIABURGER_CA_CERT=$work/init/identity/root-ca.crt
    (cd "$work" && exec "$bun" --cluster --runtime process --config "$config" > "$work/bun.log" 2>&1) &
    bun_pid=$!
    within 90 "$relish" status
    RELIABURGER_TOKEN=$("$relish" token create --name lane-admin --role admin -o json \
        | "$python" -c 'import json,sys; print(json.load(sys.stdin)["token"])')
    export RELIABURGER_TOKEN
    "$relish" status
}

web_app() { # web_app <directory>
    cat > "$work/web.toml" <<EOF
[app.web]
exec = "$python"
command = ["-m", "http.server", "18080", "--bind", "127.0.0.1", "--directory", "$work/site/$1"]
port = 18080

[app.web.health]
path = "/version"
interval = 2
timeout = 2
threshold_unhealthy = 3
threshold_healthy = 1
EOF
    "$relish" apply "$work/web.toml"
}

deploy() {
    mkdir -p "$work/site/v1" "$work/site/v2"
    echo v1 > "$work/site/v1/version"
    echo v2 > "$work/site/v2/version"
    web_app v1
    within 60 serves v1
    # A cluster places the app after apply returns, and an instance that
    # already answers can still be waiting for its first health check.
    within 30 running
}

restart() {
    local pid
    pid=$(web pid)
    kill -9 "$pid"
    within 60 restarted
    within 30 serves v1
    [ "$(web pid)" != "$pid" ]
}

roll() {
    web_app v2
    within 60 serves v2
    "$relish" history web
}

refuse_image() {
    cat > "$work/image.toml" <<'EOF'
[app.image]
image = "docker.io/library/nginx:1.27"
port = 18081
EOF
    local output status=0
    output=$("$relish" apply "$work/image.toml" 2>&1) || status=$?
    printf '%s\n' "$output"
    # A cluster takes the app and its scheduler refuses to place it ("no
    # ready node has a container runtime to run its image"); a standalone
    # node refuses the apply itself ("needs a container runtime"). Either is
    # the refusal #914 asks for. What mustn't happen is an instance that runs.
    if [ "$status" != 0 ]; then
        grep -q 'needs a container runtime' <<<"$output"
    else
        within 60 refused
        "$relish" apps -o json
    fi
    "$relish" delete image
}

refused() {
    "$relish" apps -o json | "$python" -c '
import json, sys
apps = [a for a in json.load(sys.stdin) if a["app"] == "image"]
sys.exit(not (apps and apps[0]["running"] == 0
              and "container runtime" in (apps[0].get("reason") or "")))'
}

# The profile also requires the multi-node cases, which one host can't run,
# so `relish test` exits non-zero here even when everything else passes. The
# lane judges the JSON report instead (process_runtime.py verdict): the same
# rules, except that it names those cases as not run.
acceptance() {
    "$relish" test --profile process-grill --timeout 300s -o json \
        > "$evidence/relish-test.json" 2> "$evidence/relish-test.stderr" || true
    test_summary=$("$python" "$here/process_runtime.py" summary "$evidence/relish-test.json")
    verdict=$("$python" "$here/process_runtime.py" verdict "$evidence/relish-test.json") || {
        printf '%s\n' "$verdict"
        test_summary+="; $(tr '\n' ';' <<<"$verdict")"
        return 1
    }
    printf '%s\n' "$verdict"
    [ -z "$verdict" ] || test_summary+=$'\n\n'"$(sed 's/^/- /' <<<"$verdict")"
}

step "fetch and check the candidate" fetch
step "bun at /usr/local/bin/bun" place_bun
step "one-node cluster on the process runtime" make_cluster
step "exec app healthy" deploy
step "restart after a kill" restart
step "roll to a new command" roll
step "image app refused" refuse_image
step "relish test --profile process-grill" acceptance
stage=done
