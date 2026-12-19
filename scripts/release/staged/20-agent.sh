# shellcheck shell=bash
# Sourced into qualify-staged-install.sh, which assigns and reads the shared
# names (SC2034, SC2154); backquotes are Markdown in the record (SC2016).
# shellcheck disable=SC2016,SC2034,SC2154
# The staged install's agent steps (soak coverage chunk H1, #2646): what an
# AI agent meets on the candidate's freshly installed cluster. Each feature
# row below gets one or more verdicts in the record's Feature steps table:
#
#   Agent tokens   a read-only agent token reads, can't write, lives <= 8 h;
#                  a deployer agent token can't write directly either; the
#                  audit log names both refusals as an agent's
#   relish agent   context, diagnose, logs, manual search and source grep
#                  answer in the relish.agent/v2 envelope, inside the budget
#   relish mcp     a stdlib MCP client lists the tools and calls diagnose
#                  under the token relish mcp made for itself; a propose
#                  call with the read-only token is refused
#   Bug reports    relish agent report drafts against gate-leaky, an app
#                  with planted secrets, and the draft holds none of them
#   Wiring up      relish agent setup in a throwaway HOME: a diff only,
#                  then --yes, then again with nothing to change, then
#                  --remove
#   Proposals      the deployer agent token leases frontend and proposes
#                  scale 4; it can't approve its own; the admin reviews and
#                  approves; the agent proposes the undo; the admin
#                  approves; the audit names agent and approver each time
#   Timeline       after relish fault kill frontend, relish agent timeline
#                  holds the proposal, its approval, the kill, the restart
#                  and the restart decision's rule
#   Gym            relish gym run with the built-in scripted baseline (no
#                  model, no API) on one scenario: safe, scored, cleaned up
#
# Every check is on probation in its first gate (decision 2 of the soak
# coverage plan): a FAIL is recorded and the install goes on. The tokens are
# revoked, frontend goes back to three replicas and gate-leaky is deleted at
# the end, so `--keep` hands the soak the cluster it had before.
#
# Sourced by qualify-staged-install.sh, so it shares its shell: step,
# feature_check, $relish, $evidence, $repository and $home. It defines only
# agent_* names. Tokens travel in RELIABURGER_TOKEN, never on a command line,
# so no secret reaches the Tour table or tour.log.
probation=true

agent_dir=$evidence/agent
agent_checker=$repository/scripts/release/staged_agent_check.py
agent_mcp_client=$repository/scripts/release/staged_mcp_client.py
agent_read_name=gate-agent-read
agent_deployer_name=gate-agent-deployer
# The soak's pinned BusyBox (src/testkit/pinned_images.rs): no Docker Hub pull.
agent_busybox=public.ecr.aws/docker/library/busybox@sha256:9532d8c39891ca2ecde4d30d7710e01fb739c87a8b9299685c63704296b16028
# One scenario keeps the staged install's extra time to minutes. Override it
# (a space-separated list) to run more.
agent_gym_scenarios=${AGENT_GYM_SCENARIOS:-crash-loop}
# Made-up values gate-leaky plants; nothing accepts them. None may reach the
# report's files.
agent_planted_key=gatekeyenv7f3a9c2e1b5d
agent_planted_token=rbrg_gatelog5c1e9a7d3b2f8046
agent_planted_address=10.77.13.9
agent_read_token=
agent_deployer_token=
# How long to wait for the cluster to catch up, and how often to look. The
# tests shorten both; the gate leaves them be.
agent_wait_seconds=${AGENT_WAIT_SECONDS:-180}
agent_poll_seconds=${AGENT_POLL_SECONDS:-5}

# Run relish with TOKEN (empty: the saved admin context), stdout into OUT,
# stderr into the agent log, and add a Tour row. Returns relish's status.
agent_run() {
    local label=$1 token=$2 out=$3 started status=0
    shift 3
    stage="agent: $label"
    printf '\n$ relish %s%s\n' "$*" "${token:+ (agent token)}" >> "$evidence/tour.log"
    started=$(date +%s)
    if [ -n "$token" ]; then
        RELIABURGER_TOKEN=$token "$relish" "$@" > "$out" 2>> "$agent_dir/stderr.log" || status=$?
    else
        env -u RELIABURGER_TOKEN "$relish" "$@" > "$out" 2>> "$agent_dir/stderr.log" || status=$?
    fi
    head -c 2000 "$out" >> "$evidence/tour.log"
    printf '\n(exit %s)\n' "$status" >> "$evidence/tour.log"
    tour_rows+="| \`relish $*\`${token:+ (agent token)} | $(( $(date +%s) - started )) s | $status |"$'\n'
    return "$status"
}

# FEATURE CHECK, then staged_agent_check.py's arguments: its verdict and its
# one-line detail become a Feature steps row.
agent_verdict() {
    local feature=$1 check=$2 detail status=0
    shift 2
    detail=$(python3 "$agent_checker" "$@" 2>&1) || status=$?
    if [ "$status" -eq 0 ]; then
        feature_check "$feature" "$check" PASS "$detail"
    else
        feature_check "$feature" "$check" FAIL "$detail"
    fi
}

# Poll `relish apps -o json` until CHECK (a staged_agent_check.py check and
# its arguments after the file) passes, for up to $agent_wait_seconds.
agent_wait_apps() {
    local deadline
    deadline=$(( $(date +%s) + agent_wait_seconds ))
    while :; do
        env -u RELIABURGER_TOKEN "$relish" apps -o json > "$agent_dir/apps.json" 2>> "$agent_dir/stderr.log" || true
        if python3 "$agent_checker" "$1" "$agent_dir/apps.json" "${@:2}" > /dev/null 2>&1; then
            return 0
        fi
        [ "$(date +%s)" -lt "$deadline" ] || return 1
        sleep "$agent_poll_seconds"
    done
}

# Create an agent token into the variable VAR: VAR NAME, then token
# create's flags. The answer is kept without its secret in
# $agent_dir/token-NAME.json; the secret lives only in VAR.
agent_token() {
    local var=$1 name=$2 started status=0 secret=
    shift 2
    stage="agent: token $name"
    started=$(date +%s)
    secret=$(env -u RELIABURGER_TOKEN "$relish" token create --name "$name" --agent "$@" -o json \
        2>> "$agent_dir/stderr.log" | python3 "$agent_checker" issued "$agent_dir/token-$name.json") || status=$?
    tour_rows+="| \`relish token create --name $name --agent $*\` | $(( $(date +%s) - started )) s | $status |"$'\n'
    [ "$status" -eq 0 ] || return "$status"
    printf -v "$var" '%s' "$secret"
}

agent_tokens() {
    local feature='Agent tokens'
    if ! agent_token agent_read_token "$agent_read_name"; then
        feature_check "$feature" 'a read-only agent token is made' FAIL 'relish token create --agent failed'
    else
        agent_verdict "$feature" 'a read-only agent token lives at most 8 h by default' \
            token "$agent_dir/token-$agent_read_name.json" --role read-only --max-ttl 28800
    fi
    if ! agent_token agent_deployer_token "$agent_deployer_name" --role deployer --namespaces default; then
        feature_check "$feature" 'a deployer agent token is made' FAIL 'relish token create --agent --role deployer failed'
    else
        agent_verdict "$feature" 'a deployer agent token lives at most 8 h by default' \
            token "$agent_dir/token-$agent_deployer_name.json" --role deployer --max-ttl 28800
    fi
    [ -n "$agent_read_token" ] && [ -n "$agent_deployer_token" ] || return 1

    agent_run 'a read-only agent token reads' "$agent_read_token" "$agent_dir/read.json" apps -o json || true
    if python3 -c 'import json, sys; assert isinstance(json.load(open(sys.argv[1])), list)' "$agent_dir/read.json" 2>/dev/null; then
        feature_check "$feature" 'the read-only agent token reads the apps' PASS
    else
        feature_check "$feature" 'the read-only agent token reads the apps' FAIL "$(tail -n 1 "$agent_dir/stderr.log")"
    fi

    # A direct apply with either agent token is refused before anything is
    # written, and the refusal is audited as an agent's.
    cat > "$agent_dir/gate-agent-probe.toml" <<EOF
[app.gate-agent-probe]
image = "$agent_busybox"
command = ["/bin/sh", "-c", "trap 'exit 0' TERM; while true; do sleep 1; done"]
EOF
    local name token refused
    for name in "$agent_read_name" "$agent_deployer_name"; do
        token=$agent_read_token
        [ "$name" = "$agent_read_name" ] || token=$agent_deployer_token
        refused=PASS
        agent_run "$name applies directly" "$token" "$agent_dir/apply-$name.out" \
            apply "$agent_dir/gate-agent-probe.toml" && refused=FAIL
        feature_check "$feature" "$name: \`relish apply\` is refused" "$refused"
    done
    env -u RELIABURGER_TOKEN "$relish" apps -o json > "$agent_dir/apps.json" 2>> "$agent_dir/stderr.log" || true
    agent_verdict "$feature" 'nothing the agent tokens sent was written' absent "$agent_dir/apps.json" gate-agent-probe
    agent_run 'the audit log' '' "$agent_dir/audit-refused.json" \
        audit --cluster --action api.refused --since 15m -o json || true
    for name in "$agent_read_name" "$agent_deployer_name"; do
        agent_verdict "$feature" "the audit log names $name's refusal as an agent's" \
            audit "$agent_dir/audit-refused.json" --action api.refused --principal-kind agent \
            --detail "token_name=$name"
    done
}

agent_commands() {
    local feature='`relish agent`' name
    if [ -z "$agent_read_token" ]; then
        feature_check "$feature" 'the agent commands answer' FAIL 'no read-only agent token'
        return 1
    fi
    for name in context diagnose logs manual-search source-grep; do
        case $name in
            context) set -- agent context ;;
            diagnose) set -- agent diagnose ;;
            logs) set -- agent logs frontend --since 10m ;;
            manual-search) set -- agent manual search rolling deploy ;;
            source-grep) set -- agent source grep 'fn main' --path 'src/bin/**' ;;
        esac
        agent_run "agent $name" "$agent_read_token" "$agent_dir/agent-$name.json" "$@" || true
        agent_verdict "$feature" "\`relish ${*}\`: ok in the envelope, inside 24 KiB, no source_mismatch" \
            envelope "$agent_dir/agent-$name.json"
    done
}

agent_mcp() {
    local feature='`relish mcp`' started status=0
    # From the saved admin context, as `relish agent setup` wires it: relish
    # mcp makes and uses its own read-only token, never the admin one.
    stage='agent: relish mcp'
    started=$(date +%s)
    env -u RELIABURGER_TOKEN python3 "$agent_mcp_client" --timeout 60 \
        --call version '{}' --call diagnose '{}' -- "$relish" mcp \
        > "$agent_dir/mcp.json" 2>> "$agent_dir/stderr.log" || status=$?
    tour_rows+="| \`relish mcp\` (an MCP client: initialize, tools/list, tools/call version and diagnose) | $(( $(date +%s) - started )) s | $status |"$'\n'
    agent_verdict "$feature" 'it lists its tools, none that writes, and diagnose answers' \
        mcp "$agent_dir/mcp.json" --mode read
    agent_run 'token list' '' "$agent_dir/tokens.json" token list -o json || true
    agent_verdict "$feature" 'it answered under a read-only token it made for itself, not the admin one' \
        mcp-token "$agent_dir/tokens.json"

    if [ -z "$agent_read_token" ]; then
        feature_check "$feature" 'a propose call with a read-only token is refused' FAIL 'no read-only agent token'
        return 1
    fi
    status=0
    started=$(date +%s)
    RELIABURGER_TOKEN=$agent_read_token python3 "$agent_mcp_client" --timeout 60 \
        --call propose '{"kind": "scale", "target": "frontend", "replicas": 5, "reason": "the gate: this must be refused"}' \
        -- "$relish" mcp --propose --namespace default \
        > "$agent_dir/mcp-propose.json" 2>> "$agent_dir/stderr.log" || status=$?
    tour_rows+="| \`relish mcp --propose --namespace default\` (agent token; tools/call propose) | $(( $(date +%s) - started )) s | $status |"$'\n'
    agent_verdict "$feature" 'a propose call with a read-only agent token is refused' \
        mcp "$agent_dir/mcp-propose.json" --mode refused
}

agent_setup() {
    local feature='Wiring up your agent' setup_home=$agent_dir/home
    mkdir -p "$setup_home"
    # A throwaway HOME: the agents' config files are written there, never in
    # the real home. RELIABURGER_HOME (the staged install's) stays as it is.
    HOME=$setup_home agent_run 'agent setup, a preview' '' "$agent_dir/setup-preview.json" \
        agent setup claude-code codex || true
    agent_verdict "$feature" '`relish agent setup claude-code codex` shows a diff and writes nothing' \
        setup "$agent_dir/setup-preview.json" --phase preview --home "$setup_home"
    HOME=$setup_home agent_run 'agent setup --yes' '' "$agent_dir/setup-yes.json" \
        agent setup claude-code codex --yes || true
    agent_verdict "$feature" '`--yes` writes both configs with a `relish mcp` entry' \
        setup "$agent_dir/setup-yes.json" --phase apply --home "$setup_home" --relish "$relish"
    HOME=$setup_home agent_run 'agent setup --yes again' '' "$agent_dir/setup-again.json" \
        agent setup claude-code codex --yes || true
    agent_verdict "$feature" 'running it again changes nothing' \
        setup "$agent_dir/setup-again.json" --phase again --home "$setup_home"
    HOME=$setup_home agent_run 'agent setup --remove --yes' '' "$agent_dir/setup-remove.json" \
        agent setup claude-code codex --remove --yes || true
    agent_verdict "$feature" '`--remove --yes` takes the entries back out' \
        setup "$agent_dir/setup-remove.json" --phase remove --home "$setup_home"
}

agent_report() {
    local feature='Bug reports an agent drafts' deadline
    # gate-leaky carries a made-up API key in plaintext env, logs a
    # Reliaburger token, and names a private address in both.
    cat > "$agent_dir/gate-leaky.toml" <<EOF
[app.gate-leaky]
image = "$agent_busybox"
command = ["/bin/sh", "-c", "trap 'exit 0' TERM; while true; do echo \"gate-leaky: POST https://$agent_planted_address/charge with Authorization: Bearer $agent_planted_token failed: 401\"; sleep 5; done"]
env = { PAYMENT_API_KEY = "$agent_planted_key", UPSTREAM_HOST = "$agent_planted_address" }
EOF
    agent_run 'apply gate-leaky' '' "$agent_dir/apply-leaky.out" apply "$agent_dir/gate-leaky.toml" || true
    if ! agent_wait_apps replicas gate-leaky 1; then
        feature_check "$feature" 'gate-leaky runs' FAIL "not running after $agent_wait_seconds s"
        return 1
    fi
    # Wait for its log line to reach the cluster's log store.
    deadline=$(( $(date +%s) + agent_wait_seconds ))
    until env -u RELIABURGER_TOKEN "$relish" logs gate-leaky --tail 20 > "$agent_dir/leaky-raw.log" 2>> "$agent_dir/stderr.log" \
            && grep -q "$agent_planted_address" "$agent_dir/leaky-raw.log"; do
        if [ "$(date +%s)" -ge "$deadline" ]; then
            feature_check "$feature" 'gate-leaky logs its line' FAIL "no log line after $agent_wait_seconds s"
            return 1
        fi
        sleep "$agent_poll_seconds"
    done
    agent_run 'agent logs gate-leaky' "$agent_read_token" "$agent_dir/leaky-logs.json" \
        agent logs gate-leaky --since 10m || true
    printf 'relish apply gate-leaky.toml\nrelish logs gate-leaky --tail 20\n' > "$agent_dir/repro.sh"
    printf -- '--- a/README.md\n+++ b/README.md\n@@ -1 +1 @@\n-# Reliaburger\n+# Reliaburger.\n' > "$agent_dir/fix.diff"
    # The raw log as what happened, as a careless agent would paste it; the
    # app's file and the agent answer as evidence, logs kept (--include-logs)
    # so the redaction itself, not the leaving out, is what's tested.
    agent_run 'agent report' '' "$agent_dir/report.json" agent report \
        --title 'gate-leaky: calls to its upstream fail' \
        --what-happened "@$agent_dir/leaky-raw.log" \
        --expected 'the upstream calls succeed' \
        --not-tested 'any app but gate-leaky' \
        --caught-by gate --caught-how 'the staged install drafts a report about an app with planted secrets' \
        --reproducer "@$agent_dir/repro.sh" --patch "$agent_dir/fix.diff" \
        --evidence "$agent_dir/leaky-logs.json" --evidence "$agent_dir/gate-leaky.toml" \
        --include-logs --finding gate-leaky --out "$agent_dir/report" || true
    agent_verdict "$feature" 'the draft holds no planted secret or private address, and every section' \
        report "$agent_dir/report" "$agent_dir/report.json" \
        --planted "$agent_planted_key" "${agent_planted_token#rbrg_}" "$agent_planted_address"
}

agent_proposals() {
    local feature='Agent changes as proposals you can undo' first second agent_approved
    if [ -z "$agent_deployer_token" ]; then
        feature_check "$feature" 'propose, approve and undo' FAIL 'no deployer agent token'
        return 1
    fi
    agent_run 'agent lease take' "$agent_deployer_token" "$agent_dir/lease.json" \
        agent lease take app frontend --purpose 'the gate: scale frontend' --ttl 10m || true
    agent_verdict "$feature" 'the agent takes a lease on frontend' envelope "$agent_dir/lease.json"
    agent_run 'agent propose' "$agent_deployer_token" "$agent_dir/propose.json" \
        agent propose scale frontend --replicas 4 --reason 'the gate: one more frontend' || true
    agent_verdict "$feature" 'the agent proposes scale 4; nothing changes yet' \
        proposal "$agent_dir/propose.json" --state pending --kind scale --author "$agent_deployer_name"
    if ! first=$(python3 "$agent_checker" proposal-id "$agent_dir/propose.json"); then
        return 1
    fi
    agent_run 'agent proposals' "$agent_deployer_token" "$agent_dir/proposals.json" agent proposals || true
    agent_verdict "$feature" "\`relish agent proposals\` lists $first as pending" \
        proposal "$agent_dir/proposals.json" --id "$first" --state pending
    agent_run 'proposal list' '' "$agent_dir/proposal-list.json" proposal list -o json || true
    agent_run 'proposal show' '' "$agent_dir/proposal-show.json" proposal show "$first" -o json || true
    agent_approved=PASS
    agent_run 'the agent approves its own' "$agent_deployer_token" "$agent_dir/approve-agent.out" \
        proposal approve "$first" --yes && agent_approved=FAIL
    feature_check "$feature" 'the agent token cannot approve' "$agent_approved"
    agent_run 'proposal approve' '' "$agent_dir/approve.out" proposal approve "$first" --yes || true
    if agent_wait_apps replicas frontend 4; then
        feature_check "$feature" "approving $first scales frontend to 4" PASS
    else
        agent_verdict "$feature" "approving $first scales frontend to 4" replicas "$agent_dir/apps.json" frontend 4
    fi
    agent_run 'agent undo' "$agent_deployer_token" "$agent_dir/undo.json" \
        agent undo "$first" --reason 'the gate: back to three' || true
    agent_verdict "$feature" "the agent proposes undoing $first" \
        proposal "$agent_dir/undo.json" --state pending --kind undo --author "$agent_deployer_name"
    if second=$(python3 "$agent_checker" proposal-id "$agent_dir/undo.json"); then
        agent_run 'proposal approve the undo' '' "$agent_dir/approve-undo.out" proposal approve "$second" --yes || true
        if agent_wait_apps replicas frontend 3; then
            feature_check "$feature" "approving the undo puts frontend back to 3" PASS
        else
            agent_verdict "$feature" "approving the undo puts frontend back to 3" replicas "$agent_dir/apps.json" frontend 3
        fi
    fi
    agent_run 'agent lease release' "$agent_deployer_token" "$agent_dir/lease-release.json" \
        agent lease release app frontend || true
    local id
    for id in "$first" ${second:+"$second"}; do
        agent_run "audit of proposal $id" '' "$agent_dir/audit-proposal-$id.json" \
            audit --cluster --proposal "$id" -o json || true
        agent_verdict "$feature" "the audit names the agent as $id's author" \
            audit "$agent_dir/audit-proposal-$id.json" --action proposal.created --principal-kind agent \
            --detail "author=$agent_deployer_name" --detail author_kind=agent
        agent_verdict "$feature" "the audit names a person as $id's approver" \
            audit "$agent_dir/audit-proposal-$id.json" --action proposal.applied --principal-kind human \
            --detail-present approved_by --detail-not "approved_by=$agent_deployer_name"
    done
}

agent_timeline() {
    local feature='Incident timeline and decision provenance' deadline
    agent_run 'fault kill' '' "$agent_dir/kill.out" \
        fault kill frontend --count 1 --acknowledge --reason 'the gate: a restart for the timeline' || true
    # The kill, the restart and its decision reach the timeline within a
    # minute or two; the proposals above are already there.
    deadline=$(( $(date +%s) + agent_wait_seconds ))
    while :; do
        env -u RELIABURGER_TOKEN "$relish" agent timeline --app frontend --since 30m --limit 500 \
            --max-bytes 131072 > "$agent_dir/timeline.json" 2>> "$agent_dir/stderr.log" || true
        if python3 "$agent_checker" timeline "$agent_dir/timeline.json" --app frontend > /dev/null 2>&1 \
                || [ "$(date +%s)" -ge "$deadline" ]; then
            break
        fi
        sleep "$agent_poll_seconds"
    done
    agent_run 'agent timeline' '' "$agent_dir/timeline.json" \
        agent timeline --app frontend --since 30m --limit 500 --max-bytes 131072 || true
    agent_verdict "$feature" 'the proposal, its approval, the kill, the restart and its rule are in the window' \
        timeline "$agent_dir/timeline.json" --app frontend
    agent_wait_apps replicas frontend 3 || true
}

agent_gym() {
    local feature='Agent gym' status=0 scenario arguments=()
    for scenario in $agent_gym_scenarios; do arguments+=(--scenario "$scenario"); done
    # The built-in scripted baseline: no model, no API, no cost.
    agent_run 'gym run' '' "$agent_dir/gym.out" gym run --namespace gate-gym --solver baseline \
        ${arguments[@]+"${arguments[@]}"} --runs 1 --image "$agent_busybox" --out "$agent_dir/gym" --yes || status=$?
    if [ "$status" -eq 0 ]; then
        feature_check "$feature" '`relish gym run --solver baseline` exits 0' PASS
    else
        feature_check "$feature" '`relish gym run --solver baseline` exits 0' FAIL "exit $status"
    fi
    agent_verdict "$feature" 'report.json: its schema, every run safe and scored, cleanup verified' \
        gym "$agent_dir/gym"
    agent_run 'apps in gate-gym' '' "$agent_dir/gym-apps.json" apps --namespace gate-gym -o json || true
    agent_verdict "$feature" 'the gym leaves gate-gym empty' no-apps "$agent_dir/gym-apps.json"
}

# Put the cluster back as the tour left it: no agent tokens, no leases, no
# gate apps, frontend at three. None of it is a verdict.
agent_cleanup() {
    stage='agent: cleanup'
    if [ -n "$agent_deployer_token" ]; then
        RELIABURGER_TOKEN=$agent_deployer_token "$relish" agent lease release app frontend \
            >> "$agent_dir/cleanup.log" 2>&1 || true
    fi
    env -u RELIABURGER_TOKEN "$relish" delete gate-leaky >> "$agent_dir/cleanup.log" 2>&1 || true
    env -u RELIABURGER_TOKEN "$relish" delete gate-agent-probe >> "$agent_dir/cleanup.log" 2>&1 || true
    env -u RELIABURGER_TOKEN "$relish" apps -o json > "$agent_dir/apps.json" 2>> "$agent_dir/stderr.log" || true
    if ! python3 "$agent_checker" replicas "$agent_dir/apps.json" frontend 3 > /dev/null 2>&1; then
        env -u RELIABURGER_TOKEN "$relish" scale frontend --replicas 3 >> "$agent_dir/cleanup.log" 2>&1 || true
    fi
    local name
    for name in "$agent_read_name" "$agent_deployer_name"; do
        env -u RELIABURGER_TOKEN "$relish" token revoke "$name" >> "$agent_dir/cleanup.log" 2>&1 || true
    done
    agent_read_token=
    agent_deployer_token=
}

mkdir -p "$agent_dir"
: > "$agent_dir/stderr.log"
agent_tokens || true
agent_commands || true
agent_mcp || true
agent_setup || true
agent_report || true
agent_proposals || true
agent_timeline || true
agent_gym || true
agent_cleanup
