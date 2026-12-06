#!/usr/bin/env bash
# shellcheck disable=SC2016  # backquotes in printf formats are Markdown
# Qualify a staged release candidate the way a user meets it: pipe the
# bootstrap to sh with RELIABURGER_RELEASE_BASE_URL pointing at the staged
# pre-release, run a short tour on the cluster it builds, then destroy the
# cluster and uninstall. Writes a Markdown record for docs/qualification/.
#
# Everything lives in a fresh, short RELIABURGER_HOME under /tmp (Lima's
# control sockets must fit in 104 bytes). The real ~/.reliaburger is never
# used, and the script fails if its top level or ~/.local/bin/relish changes.
#
# Usage:
#   scripts/release/qualify-staged-install.sh --base-url URL [options] [-- SETUP_ARGS...]
#
#   --base-url URL          staged directory, e.g. the staging pre-release's
#                           https://github.com/reliaburger/reliaburger/releases/download/TAG
#   --qualified-digest SHA  require candidate.json to have this SHA-256
#   --bootstrap URL|FILE    bootstrap to pipe to sh (default: the website's
#                           https://reliaburger.com/install.sh; a local file
#                           such as docs/website/install.sh is fetched as file://)
#   --manifest FILE|URL     tour manifest (default: examples/kubernetes/podinfo.yaml)
#   --demo-app FILE         the tour's build step (default: examples/demo/burger/burger.toml);
#                           built on the cluster with `relish build`, then applied
#   --record FILE           where to write the record (default: in the evidence directory)
#   --keep                  leave the cluster and the installation for debugging
#   --agent                 the agent playbook's path instead of the tour (#2557):
#                           install.sh --install-only, which must build nothing,
#                           then `relish setup --quickstart -o json`, held to the
#                           fields the playbook quotes; each `next` command, the
#                           `app`, and the report's own teardown command, after
#                           which `relish local status` finds no cluster
#   SETUP_ARGS              extra `relish setup --quickstart` options, such as
#                           --api-port when another cluster holds the defaults
#
# After the burger step the tour sources each scripts/release/staged/NN-NAME.sh
# in name order (not with --agent). A step file runs `step LABEL ARGS...` for
# each relish command, a row in the Tour table, and `feature_check FEATURE
# CHECK PASS|FAIL [DETAIL]` for each thing it proves, a row in the record's
# Feature steps table. A FAIL, or a step's command failing, fails the staged
# install; with `probation=true` set in the file, a FAIL is recorded as
# FAIL (probation) and the install goes on.
set -euo pipefail

usage() { sed -n '3,/^set -euo/p' "$0" | sed '$d; s/^# \{0,1\}//'; }
fail() { printf 'qualify: %s\n' "$*" >&2; exit 1; }

repository=$(cd "$(dirname "$0")/../.." && pwd)
base_url=
qualified_digest=
bootstrap=https://reliaburger.com/install.sh
manifest=$repository/examples/kubernetes/podinfo.yaml
demo_app=$repository/examples/demo/burger/burger.toml
staged_steps_dir=$repository/scripts/release/staged
record=
keep=false
agent=false
setup_args=()
while [ "$#" -gt 0 ]; do
    case $1 in
        --base-url) base_url=${2:-}; shift 2 ;;
        --qualified-digest) qualified_digest=${2:-}; shift 2 ;;
        --bootstrap) bootstrap=${2:-}; shift 2 ;;
        --manifest) manifest=${2:-}; shift 2 ;;
        --demo-app) demo_app=${2:-}; shift 2 ;;
        --record) record=${2:-}; shift 2 ;;
        --keep) keep=true; shift ;;
        --agent) agent=true; shift ;;
        -h|--help) usage; exit 0 ;;
        --) shift; setup_args=("$@"); break ;;
        *) usage >&2; fail "unknown argument: $1" ;;
    esac
done
[ -n "$base_url" ] || { usage >&2; fail '--base-url is required'; }
case $base_url in
    https://*[?#@\\[:space:]]*|https:///*) fail 'the base URL must be HTTPS without credentials, query or fragment' ;;
    https://?*) base_url=${base_url%/} ;;
    *) fail 'the base URL must be HTTPS' ;;
esac
if [ -n "$qualified_digest" ] && ! [[ $qualified_digest =~ ^[0-9a-f]{64}$ ]]; then
    fail '--qualified-digest must be a SHA-256 in lowercase hex'
fi
case $bootstrap in
    https://*) ;;
    /*) [ -f "$bootstrap" ] || fail "no bootstrap at $bootstrap"; bootstrap=file://$bootstrap ;;
    *) [ -f "$bootstrap" ] || fail "no bootstrap at $bootstrap"; bootstrap=file://$PWD/$bootstrap ;;
esac
command -v curl >/dev/null || fail 'curl is required'

sha256() {
    if command -v sha256sum >/dev/null; then sha256sum "$1" | awk '{print $1}'; else shasum -a 256 "$1" | awk '{print $1}'; fi
}

# What must not change: the real home's top level and the PATH link.
real_home_state() {
    ls -1A "$HOME/.reliaburger" 2>/dev/null || true
    readlink "$HOME/.local/bin/relish" 2>/dev/null || true
}
real_before=$(real_home_state)

evidence=$(mktemp -d "${TMPDIR:-/tmp}/reliaburger-qualify.XXXXXX")
home=$(mktemp -d /tmp/rbq.XXXXXX)
case $home in
    "$HOME/.reliaburger"|"$HOME/.reliaburger/"*) fail "refusing to use $home" ;;
esac
[ -z "$(ls -A "$home")" ] || fail "$home is not empty"
[ -n "$record" ] || record=$evidence/record.md
[ ! -e "$record" ] || fail "$record already exists"
export RELIABURGER_HOME=$home
# No rc-file prompt and no ~/.local/bin link: an isolated home never gets one.
export RELIABURGER_NO_MODIFY_PATH=1
relish=$home/bin/relish
printf 'evidence: %s\nRELIABURGER_HOME: %s\n' "$evidence" "$home"

stage=preparing
result=FAIL
install_seconds=
tour_rows=
feature_rows=
teardown=skipped

# Run one tour command, keeping its output and duration.
step() {
    local label=$1 started status=0
    shift
    stage=$label
    printf '\n$ relish %s\n' "$*" | tee -a "$evidence/tour.log"
    started=$(date +%s)
    "$relish" "$@" 2>&1 | tee -a "$evidence/tour.log" || status=$?
    tour_rows+="| \`relish $*\` | $(( $(date +%s) - started )) s | $status |"$'\n'
    return "$status"
}

# One feature step's verdict: a row in the record's Feature steps table. A
# FAIL fails the run, unless the step file set probation=true.
feature_check() {
    local verdict=$3
    if [ "$verdict" != PASS ] && [ "${probation:-false}" = true ]; then verdict='FAIL (probation)'; fi
    feature_rows+="| $1 | $2 | $verdict |"$'\n'
    printf '%s: %s: %s%s\n' "$verdict" "$1" "$2" "${4:+: $4}" | tee -a "$evidence/tour.log"
    case $verdict in PASS|'FAIL (probation)') ;; *) fail "$1: $2${4:+: $4}" ;; esac
}

# The staged install's feature steps, NN-NAME.sh, in name order.
staged_step_files() {
    local file
    for file in "$1"/[0-9][0-9]-*.sh; do
        if [ -f "$file" ]; then printf '%s\n' "$file"; fi
    done | LC_ALL=C sort
}

# Source each feature step after the tour's own. A step file shares the
# tour's shell: step, feature_check, $relish, $evidence and ingress_origin.
run_staged_steps() {
    local file files=()
    while IFS= read -r file; do files+=("$file"); done < <(staged_step_files "$staged_steps_dir")
    for file in ${files[@]+"${files[@]}"}; do
        probation=false
        stage="feature step ${file##*/}"
        # shellcheck source=/dev/null
        . "$file"
    done
    probation=false
}

# The demo app's apps from one image, all running: three counters, the
# diner and one of each burger layer.
burger_apps='counter diner top-bun lettuce tomato cheese patty bottom-bun'
burgers_running() {
    "$relish" apps --instances 2>/dev/null | awk -v apps="$burger_apps" '
        $1 == "NODE" { rows = 1; next }
        rows && $5 == "running" { n[$3]++ }
        END {
            split(apps, want, " ")
            for (i in want) if (n[want[i]] < 1) exit 1
            exit !(n["counter"] >= 3)
        }'
}

# The quickstart's ingress forward, from the context setup saved.
ingress_origin() {
    sed -n 's/.*"ingress_http": *"\([^"]*\)".*/\1/p' "$home/context.json" 2>/dev/null | head -n 1
}

# Every instance running, with at least one of each tour app.
apps_running() {
    "$relish" apps --instances 2>/dev/null | awk '
        $1 == "NODE" { rows = 1; next }
        rows && NF >= 5 { seen[$3] = 1; if ($5 != "running") pending = 1 }
        END { exit !(!pending && seen["frontend"] && seen["backend"] && seen["redis"] && seen["loadgen"]) }'
}

host_details() {
    printf -- '- Host: `%s`\n' "$(uname -srm)"
    if [ "$(uname -s)" = Darwin ]; then
        printf -- '- macOS %s, %s, %s GiB\n' "$(sw_vers -productVersion)" \
            "$(sysctl -n machdep.cpu.brand_string)" "$(( $(sysctl -n hw.memsize) / 1073741824 ))"
    else
        # shellcheck source=/dev/null
        printf -- '- %s, %s, %s GiB\n' "$(. /etc/os-release && printf '%s' "$PRETTY_NAME")" \
            "$(awk -F': ' '/^model name/ {print $2; exit}' /proc/cpuinfo)" \
            "$(awk '/^MemTotal/ {print int($2 / 1048576); exit}' /proc/meminfo)"
    fi
}

# Every downloaded file, and the candidate asset whose digest it has. Lima's
# tarball isn't ours; the CLI, the guest image and both Linux binaries must be.
cache_digests() {
    local path digest asset missing=0
    printf '| File | SHA-256 | Candidate asset |\n|---|---|---|\n'
    while IFS= read -r path; do
        digest=$(sha256 "$path")
        asset=$(awk -v d="$digest" '$1 == d {print $2; exit}' "$evidence/SHA256SUMS")
        printf '| `%s` | `%s` | %s |\n' "${path#"$home"/}" "$digest" "${asset:-not a release asset}"
        case ${path##*/} in
            relish|bun-*|relish-*|*.qcow2) [ -n "$asset" ] || missing=1 ;;
        esac
    done < <({ printf '%s\n' "$relish"; find "$home/cache" -type f ! -name '*.partial' 2>/dev/null; } | sort)
    return "$missing"
}

write_record() {
    {
        printf '# Staged install qualification: %s\n\n' "$result"
        printf '%s. `curl | sh` against a staged candidate, from empty caches in an\n' "$(date '+%-d %B %Y')"
        if [ "$agent" = true ]; then
            printf 'isolated `RELIABURGER_HOME`, then the agent playbook'"'"'s checks and the\nreport'"'"'s own teardown.\n\n'
        else
            printf 'isolated `RELIABURGER_HOME`, then a short tour and teardown.\n\n'
        fi
        printf '## Setup\n\n'
        host_details
        printf -- '- Staged base URL: <%s>\n' "$base_url"
        printf -- '- Bootstrap: `%s` (SHA-256 `%s`)\n' "$bootstrap" "${bootstrap_digest:-not fetched}"
        printf -- '- `candidate.json` SHA-256: `%s`%s\n' "${candidate_digest:-not fetched}" \
            "${qualified_digest:+ (required: \`$qualified_digest\`)}"
        if [ "$agent" = true ]; then
            printf -- '- Commands: `curl -fsSL %s | RELIABURGER_RELEASE_BASE_URL=%s sh -s -- --install-only`, then `relish %s%s`\n' \
                "$bootstrap" "$base_url" "${agent_setup_command[*]:-setup --quickstart -o json}" "${setup_args[*]+ ${setup_args[*]}}"
        else
            printf -- '- Command: `curl -fsSL %s | RELIABURGER_RELEASE_BASE_URL=%s sh -s -- --laptop --timings%s`\n' \
                "$bootstrap" "$base_url" "${setup_args[*]+ ${setup_args[*]}}"
        fi
        printf -- '- Relish: `%s`\n' "${relish_version:-not installed}"
        if [ "$result" = PASS ]; then printf -- '- Finished every step\n\n'; else printf -- '- Failed during: %s\n\n' "$stage"; fi
        printf '## Install\n\n'
        printf 'Wall time from the first `curl` to a ready cluster: %s s.\n\n' "${install_seconds:-n/a}"
        if [ "$agent" = true ] && [ -f "$evidence/setup.log" ]; then
            printf '```\n'
            sed -n '/^where the time went/,$p' "$evidence/setup.log"
            printf '```\n\n'
        elif [ -f "$evidence/install.log" ]; then
            printf '```\n'
            sed -n '/^where the time went/,$p' "$evidence/install.log"
            printf '```\n\n'
        fi
        if [ -f "$evidence/timings.json" ]; then
            printf '<details><summary>timings.json</summary>\n\n```json\n'
            cat "$evidence/timings.json"
            printf '```\n\n</details>\n\n'
        fi
        printf '## Downloaded bytes\n\n'
        cat "$evidence/digests.md" 2>/dev/null || printf 'Not collected.\n'
        if [ "$agent" = true ]; then
            printf '## Agent playbook\n\n| Check | Result | Detail |\n|---|---|---|\n%s\n' "$agent_rows"
            if [ -s "$evidence/setup.json" ]; then
                printf '### setup --quickstart -o json (stdout)\n\n```json\n'
                cat "$evidence/setup.json"
                printf '```\n\n'
            fi
            if [ -s "$evidence/next.log" ]; then
                printf '<details><summary>The next commands</summary>\n\n```\n'
                sed 's/[[:cntrl:]]\[[0-9;]*m//g' "$evidence/next.log"
                printf '```\n\n</details>\n\n'
            fi
            if [ -s "$evidence/agent-teardown.log" ]; then
                printf '### The report'"'"'s teardown\n\n```\n'
                cat "$evidence/agent-teardown.log"
                printf '```\n\n'
            fi
        else
            printf '\n## Tour\n\n| Command | Time | Exit |\n|---|---|---|\n%s\n' "$tour_rows"
            if [ -n "$feature_rows" ]; then
                printf '## Feature steps\n\n| Feature | Check | PASS or FAIL |\n|---|---|---|\n%s\n' "$feature_rows"
            fi
        fi
        printf '## Teardown\n\n%s\n\n' "$teardown"
        printf 'Evidence (logs, timings, candidate record): `%s`\n' "$evidence"
    } > "$record"
}

teardown_cluster() {
    local name leftover
    if [ ! -x "$relish" ]; then
        teardown='nothing was installed'
        rm -rf "$home"
        return 0
    fi
    for name in $(clusters_on_disk); do
        "$relish" local destroy --name "$name" --yes >>"$evidence/teardown.log" 2>&1 \
            || { teardown="\`relish local destroy --name $name --yes\` failed; $home is left in place"; return 1; }
    done
    "$relish" uninstall --yes >>"$evidence/teardown.log" 2>&1 \
        || { teardown="\`relish uninstall --yes\` failed; $home is left in place"; return 1; }
    # Uninstall keeps what it didn't create, such as the saved context.
    leftover=$(find "$home" -mindepth 1 -maxdepth 1 -exec basename {} \; 2>/dev/null | tr '\n' ' ')
    teardown="\`relish local destroy --yes\` and \`relish uninstall --yes\` succeeded${leftover:+; they left ${leftover% }}"
    rm -rf "$home"
}

finish() {
    local status=$?
    trap - EXIT
    if [ "$keep" = true ]; then
        teardown="kept for debugging: RELIABURGER_HOME=$home"
    else
        if ! teardown_cluster; then
            status=1
            [ "$result" != PASS ] || stage=teardown
        fi
    fi
    if [ "$(real_home_state)" != "$real_before" ]; then
        printf 'qualify: ~/.reliaburger or ~/.local/bin/relish changed during the run\n' >&2
        teardown="$teardown. **The real ~/.reliaburger or ~/.local/bin/relish changed during the run.**"
        result=FAIL
        status=1
    fi
    [ "$status" -eq 0 ] || result=FAIL
    write_record
    printf '\n%s: record written to %s\n' "$result" "$record"
    exit "$status"
}
trap finish EXIT
trap 'exit 130' INT
trap 'exit 143' TERM HUP

stage='fetching the candidate record'
curl -fsSL --proto '=https' "$base_url/candidate.json" -o "$evidence/candidate.json"
curl -fsSL --proto '=https' "$base_url/SHA256SUMS" -o "$evidence/SHA256SUMS"
candidate_digest=$(sha256 "$evidence/candidate.json")
if [ -n "$qualified_digest" ] && [ "$candidate_digest" != "$qualified_digest" ]; then
    fail "candidate.json has SHA-256 $candidate_digest, not the qualified $qualified_digest"
fi
# candidate.json is indented, sorted JSON: the asset's sha256 is the next line.
sums_expected=$(grep -A1 '"SHA256SUMS": {' "$evidence/candidate.json" | sed -n 's/.*"sha256": "\([0-9a-f]*\)".*/\1/p')
[ "$(sha256 "$evidence/SHA256SUMS")" = "$sums_expected" ] || fail 'SHA256SUMS differs from candidate.json'
curl -fsSL "$bootstrap" -o "$evidence/bootstrap.sh"
bootstrap_digest=$(sha256 "$evidence/bootstrap.sh")

# One row of the agent playbook's table; a FAIL stops the run.
agent_rows=
agent_check() {
    agent_rows+="| $1 | $2 | $3 |"$'\n'
    printf '%s: %s: %s\n' "$2" "$1" "$3"
    [ "$2" = PASS ] || fail "$1: $3"
}

# The managed Lima's VMs under this home, one name a line.
lima_vms() {
    local limactl
    limactl=$(find "$home/tools" -path '*/bin/limactl' -type f 2>/dev/null | head -n 1)
    [ -n "$limactl" ] && [ -d "$home/lima" ] || return 0
    LIMA_HOME=$home/lima "$limactl" list --format '{{.Name}}' 2>/dev/null || true
}

# Run a command line in a 40-row, 160-column pseudo-terminal, typing q after
# two seconds. util-linux's script takes the command with -c; BSD's, on macOS,
# after the log file. With its input piped, script gives the program a 0 x 0
# window, and a q typed at once is read before the first frame: either way a
# full-screen program draws nothing and still exits 0.
in_terminal() {
    local command="stty rows 40 cols 160; $1"
    if script --version >/dev/null 2>&1; then
        { sleep 2; printf q; } | PATH=$home/bin:$PATH script -qec "$command" /dev/null
    else
        { sleep 2; printf q; } | PATH=$home/bin:$PATH script -q /dev/null bash -c "$command"
    fi
}

# Clusters with files on disk. `relish local destroy` keeps a destroyed
# cluster's operation.lock, so a concurrent setup can't lock another file.
clusters_on_disk() {
    local cluster
    for cluster in "$home"/clusters/*/; do
        [ -d "$cluster" ] || continue
        [ -z "$(find "$cluster" -mindepth 1 -maxdepth 1 ! -name operation.lock 2>/dev/null)" ] ||
            basename "$cluster"
    done
}

if [ "$agent" = true ]; then
    agent_setup=$repository/scripts/release/agent_setup.py
    stage='install only (curl | sh -s -- --install-only)'
    started=$(date +%s)
    curl -fsSL "$bootstrap" | RELIABURGER_RELEASE_BASE_URL=$base_url \
        sh -s -- --install-only 2>&1 | tee "$evidence/install.log"
    relish_version=$("$relish" --version)
    built="$(clusters_on_disk)$(lima_vms)"
    if [ -z "$built" ]; then
        agent_check '`install.sh --install-only` builds no cluster' PASS "$relish_version installed; no cluster directory and no Lima VM"
    else
        agent_check '`install.sh --install-only` builds no cluster' FAIL "found $(printf '%s' "$built" | tr '\n' ' ')"
    fi

    stage='setup --quickstart -o json'
    # The playbook's command, as an agent types it. A staged candidate also
    # needs --release-mirror, which the installer adds only to a setup it
    # runs itself; the published release is where setup looks anyway.
    agent_setup_command=(setup --quickstart -o json)
    published=https://github.com/reliaburger/reliaburger/releases/download/v${relish_version#relish }
    published=${published%% *}
    [ "$base_url" = "$published" ] || agent_setup_command+=(--release-mirror "$base_url")
    setup_status=0
    # stderr goes to the terminal and setup.log through a pipe, not a
    # process substitution: bash doesn't wait for one, so the grep below
    # could read the log before tee had written it. A pipeline ends when tee
    # does, and pipefail keeps setup's exit status.
    "$relish" "${agent_setup_command[@]}" ${setup_args[@]+"${setup_args[@]}"} \
        2>&1 > "$evidence/setup.json" | tee "$evidence/setup.log" >&2 || setup_status=$?
    install_seconds=$(( $(date +%s) - started ))
    for timings in "$home"/clusters/*/timings.json; do
        if [ -f "$timings" ]; then cp "$timings" "$evidence/timings.json"; fi
    done
    [ "$setup_status" -eq 0 ] || agent_check '`relish setup --quickstart -o json`' FAIL "exit $setup_status"
    agent_check '`relish setup --quickstart -o json`' PASS "exit 0, in $(python3 "$agent_setup" get "$evidence/setup.json" seconds) s"
    if [ "$base_url" != "$published" ]; then
        grep -q 'using an explicit release mirror' "$evidence/setup.log" \
            || fail 'setup did not use the staged mirror'
    fi
    if problems=$(python3 "$agent_setup" check "$evidence/setup.json" --kind laptop 2>&1); then
        agent_check 'the JSON report' PASS 'one document on stdout, with nodes (each with ssh), api, app, context, back_up, root_backup, next, teardown {kind: command} and warnings'
    else
        agent_check 'the JSON report' FAIL "$(printf '%s' "$problems" | tr '\n' ';')"
    fi
    stage='checking downloaded bytes'
    cache_digests > "$evidence/digests.md" \
        || fail 'a downloaded CLI, agent or guest image is not a candidate asset'

    stage='the next commands'
    : > "$evidence/next.log"
    while IFS= read -r command; do
        printf '$ %s\n' "$command" >> "$evidence/next.log"
        status=0
        PATH=$home/bin:$PATH bash -c "$command" > "$evidence/next-one.log" 2>&1 < /dev/null || status=$?
        cat "$evidence/next-one.log" >> "$evidence/next.log"
        if [ "$status" -eq 0 ]; then
            agent_check "next: \`$command\`" PASS 'exit 0'
        elif grep -q 'needs a terminal' "$evidence/next-one.log"; then
            # `relish manual tour` is for the human: the playbook has the
            # agent read the tour as Markdown. Run it as they would, in a
            # terminal, and quit with q.
            printf '(in a terminal, then q)\n' >> "$evidence/next.log"
            status=0
            in_terminal "$command" > "$evidence/next-one.log" 2>&1 || status=$?
            if [ "$status" -eq 0 ]; then
                agent_check "next: \`$command\`" PASS 'exit 0 in a terminal; without one it refuses, as the playbook says, so an agent hands it to its human'
            else
                agent_check "next: \`$command\`" FAIL "exit $status in a terminal"
            fi
        else
            agent_check "next: \`$command\`" FAIL "exit $status"
        fi
    done < <(python3 "$agent_setup" next "$evidence/setup.json")

    stage='the app answers'
    app=$(python3 "$agent_setup" get "$evidence/setup.json" app)
    deadline=$(( $(date +%s) + 60 ))
    until curl -fsS --max-time 10 "$app" > "$evidence/app.txt" 2>&1; do
        [ "$(date +%s)" -lt "$deadline" ] || agent_check 'the app answers' FAIL "\`curl $app\`: $(tail -n 1 "$evidence/app.txt")"
        sleep 3
    done
    agent_check 'the app answers' PASS "\`curl $app\`: $(head -c 120 "$evidence/app.txt" | tr '\n' ' ')"

    stage="the report's teardown"
    cluster=$(python3 "$agent_setup" get "$evidence/setup.json" cluster)
    teardown_command=$(python3 "$agent_setup" get "$evidence/setup.json" teardown.run)
    status=0
    PATH=$home/bin:$PATH bash -c "$teardown_command" > "$evidence/agent-teardown.log" 2>&1 < /dev/null || status=$?
    [ "$status" -eq 0 ] || agent_check "teardown: \`$teardown_command\`" FAIL "exit $status"
    agent_check "teardown: \`$teardown_command\`" PASS 'exit 0'
    # Exit 5 with the `not_found` envelope (#2577), not just any failure:
    # a crash, or a regression to exit 1, isn't "no such cluster".
    printf '\n$ relish local status --name %s -o json\n' "$cluster" >> "$evidence/agent-teardown.log"
    status=0
    "$relish" local status --name "$cluster" -o json > "$evidence/status-after.json" \
        2>> "$evidence/agent-teardown.log" || status=$?
    cat "$evidence/status-after.json" >> "$evidence/agent-teardown.log"
    left="$(clusters_on_disk)$(lima_vms)"
    envelope_problems=$(python3 "$agent_setup" not-found "$evidence/status-after.json" 2>&1) || true
    if [ "$status" -eq 5 ] && [ -z "$envelope_problems" ] && [ -z "$left" ]; then
        agent_check '`relish local status` afterwards' PASS "exit 5, not_found: no cluster $cluster, no cluster directory and no Lima VM"
    elif [ "$status" -eq 5 ] && [ -z "$left" ]; then
        agent_check '`relish local status` afterwards' FAIL "exit 5, but $(printf '%s' "$envelope_problems" | tr '\n' ' ')"
    else
        agent_check '`relish local status` afterwards' FAIL "exit $status; left: $(printf '%s' "$left" | tr '\n' ' ')"
    fi
    result=PASS
    exit 0
fi

stage='install (curl | sh)'
started=$(date +%s)
# The same pipeline a user types; --laptop picks the laptop cluster, and the
# installer passes --timings on to setup.
# (`${a[@]+...}` because macOS's bash 3.2 calls an empty array unbound.)
curl -fsSL "$bootstrap" | RELIABURGER_RELEASE_BASE_URL=$base_url \
    sh -s -- --laptop --timings ${setup_args[@]+"${setup_args[@]}"} 2>&1 | tee "$evidence/install.log"
install_seconds=$(( $(date +%s) - started ))
relish_version=$("$relish" --version)
grep -q 'using an explicit release mirror' "$evidence/install.log" \
    || fail 'setup did not use the staged mirror'
for timings in "$home"/clusters/*/timings.json; do
    if [ -f "$timings" ]; then cp "$timings" "$evidence/timings.json"; fi
done
stage='checking downloaded bytes'
cache_digests > "$evidence/digests.md" \
    || fail 'a downloaded CLI, agent or guest image is not a candidate asset'

step 'apply the tour manifest' apply -f "$manifest"
stage='waiting for the tour apps'
deadline=$(( $(date +%s) + 300 ))
until apps_running; do
    if [ "$(date +%s)" -ge "$deadline" ]; then
        "$relish" status >>"$evidence/tour.log" 2>&1 || true
        fail 'tour apps not running after 300 s'
    fi
    sleep 5
done
step 'status' status
step 'path' path frontend --to redis
sleep 10
step 'metrics' metrics frontend

# `relish wtf` asks every node for its GitOps view through node 1's relay. A
# route missing from the relay's list left that check UNKNOWN on every
# cluster (#1286). With GitOps unconfigured, as here, a healthy check prints
# no row at all, so what's gated is that gitops isn't UNKNOWN. Only gitops is
# gated: wtf's other verdicts on a cluster this young belong to the soak.
stage='relish wtf checks GitOps on every node'
printf '\n$ relish wtf\n' | tee -a "$evidence/tour.log"
started=$(date +%s)
wtf_status=0
"$relish" wtf > "$evidence/wtf.txt" 2>&1 || wtf_status=$?
tee -a "$evidence/tour.log" < "$evidence/wtf.txt"
tour_rows+="| \`relish wtf\` | $(( $(date +%s) - started )) s | $wtf_status |"$'\n'
awk '/^[A-Z]+ \([0-9]+\)$/ { section = $1 }
     section == "UNKNOWN" && $1 == "[gitops]" { unknown = 1 }
     /^Summary: / { summary = 1 }
     END { exit !(summary && !unknown) }' "$evidence/wtf.txt" \
    || fail 'relish wtf could not check GitOps on every node (#1286)'

# The tour's build step, unconditionally: the release's guest image carries
# Buildah, so a candidate whose nodes can't build fails here rather than in
# front of a user. The build's own wait bounds it (960 s by default).
step 'build the demo app' build "$demo_app"
step 'apply the demo app' apply "$demo_app"
stage='waiting for the demo app'
deadline=$(( $(date +%s) + 180 ))
until burgers_running; do
    if [ "$(date +%s)" -ge "$deadline" ]; then
        "$relish" status >>"$evidence/tour.log" 2>&1 || true
        fail 'burger not running after 180 s'
    fi
    sleep 5
done
stage='a whole burger through the ingress'
ingress=$(ingress_origin)
ingress=${ingress:-http://127.0.0.1:18080}
deadline=$(( $(date +%s) + 60 ))
# A complete burger has every layer, each found by its service name, so it
# proves the built image runs, the ingress routes to the counter and the
# counter found all six layers by name.
until burger=$(curl -fsS -H 'Host: burger.localhost' -H 'Accept: application/json' "$ingress/" 2>>"$evidence/tour.log") \
        && printf '%s\n' "$burger" | grep -q '"complete":true'; do
    if [ "$(date +%s)" -ge "$deadline" ]; then
        fail "no whole burger through $ingress after 60 s"
    fi
    sleep 3
done
printf '\n$ curl -H "Host: burger.localhost" %s/\n' "$ingress" | tee -a "$evidence/tour.log"
curl -fsS -H 'Host: burger.localhost' "$ingress/" 2>&1 | tee -a "$evidence/tour.log" || true
tour_rows+="| \`curl http://burger.localhost/\` (through $ingress) | | 0 |"$'\n'
# qualify-sustained.sh soaks the cluster this leaves (--keep); hand it the
# same apps as before the build step.
for app in $burger_apps; do
    step "remove the demo app's $app" delete "$app"
done
run_staged_steps
result=PASS
