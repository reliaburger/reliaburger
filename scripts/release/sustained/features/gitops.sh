# shellcheck shell=bash
# The gitops feature (the soak coverage plan's chunk M, #2646): Sync from
# Git while the soak's faults run. Sourcing this file defines functions and
# does nothing else.
#
# The Mac runs `git daemon` on a loopback port, under soak_host_service.py,
# which stops it when the harness ($$) goes, after the run's length plus six
# hours, or at the finish, whichever is first. Its base directory is
# $evidence/gitops, holding the bare repository soak.git (and the clone the
# harness commits from, work/). The guests reach it through Lima's host
# address, git://host.lima.internal:PORT/soak.git, and the cluster is
# pointed at it with `relish gitops set`, polling every 15 s.
#
# The repository declares the namespace soak-gitops and two busybox apps,
# soak-git-a (its env carries the step) and soak-git-b. Each cycle slot
# commits the next step; every third cycle (2, 5, ...) deletes soak-git-b and
# the next puts it back; and cycles 1, 4, 7 commit an app with a `script`
# and no signature, which the cluster must refuse while it keeps running the
# commit before, then revert it. Each step waits until the cluster runs the
# repository's HEAD (soak_features/gitops.py converged), at most 120 s, and
# is recorded as an action the checker judges.
#
# The harness sets evidence, repository, feature_checks_dir, duration and
# quiet_tail.
# shellcheck disable=SC2154

GITOPS_NAMESPACE=soak-gitops
# Seconds a commit may take to run (soak_features/gitops.py LIMIT), and
# the refusal of the unsigned one (REFUSE_LIMIT), and the first sync.
GITOPS_LIMIT=120
GITOPS_REFUSE_LIMIT=90
GITOPS_INITIAL_LIMIT=300
GITOPS_POLL_SECONDS=15
GITOPS_BUSYBOX="public.ecr.aws/docker/library/busybox@sha256:9532d8c39891ca2ecde4d30d7710e01fb739c87a8b9299685c63704296b16028"

gitops_helper() { python3 "$feature_checks_dir/gitops.py" "$@"; }
gitops_service() { python3 "$repository/scripts/release/soak_host_service.py" "$@"; }

# The server's port: chosen once, free on the loopback, kept in metadata so a
# resumed run serves the URL the cluster already has.
gitops_port() {
    local port
    port=$(meta_get gitops_port)
    if [ -z "$port" ]; then
        port=$(python3 -I -c '
import random, socket
while True:
    port = random.randrange(20000, 30000)
    with socket.socket() as probe:
        try:
            probe.bind(("127.0.0.1", port))
        except OSError:
            continue
    print(port)
    break') || return 1
        meta gitops_port "json:$port"
    fi
    echo "$port"
}

gitops_url() { echo "git://host.lima.internal:$(gitops_port)/soak.git"; }

# gitops_write_tree DIRECTORY STEP present|absent [unsigned]: the
# repository's files at STEP, with or without soak-git-b, and with the
# unsigned script app when asked.
gitops_write_tree() {
    local directory=$1 step=$2 b=$3 unsigned=${4:-}
    [[ $step =~ ^[0-9]+$ ]] || return 1
    cat > "$directory/soak.toml" <<TOML
# The gitops soak feature's repository (scripts/release/sustained/features/gitops.sh).
[namespace.$GITOPS_NAMESPACE]

[app.soak-git-a]
namespace = "$GITOPS_NAMESPACE"
image = "$GITOPS_BUSYBOX"
command = ["/bin/sh", "-c", "trap 'exit 0' TERM; while true; do sleep 5; done"]
replicas = 1
memory = "2Mi-16Mi"
env = { SOAK_GITOPS_STEP = "$step" }
TOML
    if [ "$b" = present ]; then
        cat > "$directory/soak-b.toml" <<TOML
[app.soak-git-b]
namespace = "$GITOPS_NAMESPACE"
image = "$GITOPS_BUSYBOX"
command = ["/bin/sh", "-c", "trap 'exit 0' TERM; while true; do sleep 5; done"]
replicas = 1
memory = "2Mi-16Mi"
TOML
    else
        rm -f "$directory/soak-b.toml"
    fi
    if [ "$unsigned" = unsigned ]; then
        cat > "$directory/unsigned.toml" <<TOML
# No signature: the cluster must refuse this commit, since it adds a script.
[app.soak-git-script]
namespace = "$GITOPS_NAMESPACE"
script = "echo this commit should never run"
TOML
    else
        rm -f "$directory/unsigned.toml"
    fi
}

# The bare repository, and the clone the harness commits from, with step 0.
gitops_repository_ensure() {
    local directory=$evidence/gitops work=$evidence/gitops/work
    mkdir -p "$directory" || return 1
    [ -d "$directory/soak.git" ] || git init -q --bare -b main "$directory/soak.git" || return 1
    if [ ! -d "$work/.git" ]; then
        git clone -q "$directory/soak.git" "$work" 2> /dev/null || return 1
        git -C "$work" config user.name 'Reliaburger soak' || return 1
        git -C "$work" config user.email soak@reliaburger.invalid || return 1
        # The commits must be unsigned whatever the host's own git config says.
        git -C "$work" config commit.gpgsign false || return 1
        git -C "$work" checkout -q -B main || return 1
    fi
    if ! git -C "$work" rev-parse -q --verify HEAD > /dev/null; then
        gitops_step_commit 0 present > /dev/null || return 1
    fi
}

# gitops_step_commit STEP present|absent [unsigned]: commit and push the
# tree at STEP; print the commit.
gitops_step_commit() {
    local work=$evidence/gitops/work message="soak gitops: step $1, soak-git-b $2"
    [ -z "${3:-}" ] || message="$message, an unsigned script"
    gitops_write_tree "$work" "$1" "$2" "${3:-}" || return 1
    git -C "$work" add -A > /dev/null || return 1
    git -C "$work" commit -q -m "$message" > /dev/null || return 1
    git -C "$work" push -q origin main > /dev/null 2>&1 || return 1
    meta gitops_step "json:$1"
    meta gitops_b "$2"
    git -C "$work" rev-parse HEAD
}

gitops_head() { git -C "$evidence/gitops/work" rev-parse HEAD; }

# Start the Git server unless it's running.
gitops_server_ensure() {
    local directory=$evidence/gitops port tries=0
    port=$(gitops_port) || return 1
    gitops_repository_ensure || return 1
    if gitops_service alive --dir "$directory"; then return 0; fi
    gitops_service run --dir "$directory" --parent "$$" --max-seconds $(( ${duration:-0} + ${quiet_tail:-0} + 21600 )) \
        -- git daemon --reuseaddr --listen=127.0.0.1 --port="$port" --base-path="$directory" --export-all \
        < /dev/null >> "$directory/server.log" 2>&1 &
    until git ls-remote "git://127.0.0.1:$port/soak.git" > /dev/null 2>&1; do
        tries=$(( tries + 1 ))
        [ "$tries" -lt 100 ] || return 1
        sleep 0.2
    done
}

# gitops_record KIND ID START OUTCOME DETAIL FIELD=JSON...: one action for
# the checker.
gitops_record() {
    local kind=$1 id=$2 start=$3 outcome=$4 detail=$5 field fields=()
    shift 5
    for field in "$@"; do fields+=(--field "$field"); done
    gitops_service action --dir "$evidence/gitops" --kind "$kind" --id "$id" --start "$start" --end "$(date +%s)" \
        --outcome "$outcome" ${detail:+--detail "$detail"} ${fields[@]+"${fields[@]}"}
}

# gitops_read DIRECTORY: what the cluster says now, for the helper.
gitops_read() {
    local directory=$1 node
    node=$(api_node) || node=
    if [ -z "$node" ]; then
        : > "$directory/status.json"; : > "$directory/a.json"; : > "$directory/apps.json"
        echo '[]' > "$directory/instances.json"
        return 0
    fi
    api_get "$node" /v1/gitops > "$directory/status.json" 2> /dev/null || : > "$directory/status.json"
    api_get "$node" "/v1/apps/soak-git-a/$GITOPS_NAMESPACE/spec" > "$directory/a.json" 2> /dev/null || : > "$directory/a.json"
    api_get "$node" /v1/diagnostics/apps > "$directory/apps.json" 2> /dev/null || : > "$directory/apps.json"
    instances_json > "$directory/instances.json" 2> /dev/null || echo '[]' > "$directory/instances.json"
}

# gitops_wait SHA STEP present|absent LIMIT: wait until the cluster runs
# SHA, at most LIMIT seconds (less if the slot has less left, never under
# 15). Prints the seconds it took, or why it never did and fails.
gitops_wait() {
    local sha=$1 step=$2 b=$3 limit directory=$evidence/gitops/read started deadline reason
    limit=$(feature_wait "$4")
    [ "$limit" -ge 15 ] || limit=15
    mkdir -p "$directory" || return 1
    started=$(date +%s)
    deadline=$(( started + limit ))
    while :; do
        gitops_read "$directory"
        if reason=$(gitops_helper converged --status "$directory/status.json" --spec-a "$directory/a.json" \
            --apps "$directory/apps.json" --instances "$directory/instances.json" --sha "$sha" --step "$step" --b "$b"); then
            echo $(( $(date +%s) - started ))
            return 0
        fi
        [ "$(date +%s)" -lt "$deadline" ] || break
        sleep 3
    done
    echo "not running ${sha:0:12} after $(( $(date +%s) - started )) s: $reason"
    return 1
}

# gitops_wait_refused BAD GOOD LIMIT: wait until the cluster refuses BAD,
# still running GOOD; prints the seconds, or fails.
gitops_wait_refused() {
    local bad=$1 limit directory=$evidence/gitops/read started deadline node
    limit=$(feature_wait "$3")
    [ "$limit" -ge 15 ] || limit=15
    mkdir -p "$directory" || return 1
    started=$(date +%s)
    deadline=$(( started + limit ))
    while :; do
        node=$(api_node) || node=
        if [ -n "$node" ] && api_get "$node" /v1/gitops > "$directory/refused.json" 2> /dev/null \
            && gitops_helper refused --status "$directory/refused.json" --sha "$bad"; then
            echo $(( $(date +%s) - started ))
            return 0
        fi
        [ "$(date +%s)" -lt "$deadline" ] || break
        sleep 3
    done
    echo "no refusal of ${bad:0:12} within $limit s (the cluster still ran ${2:0:12} before it)"
    return 1
}

gitops_configured() {
    local node url
    url=$(gitops_url) || return 1
    node=$(api_node) || return 1
    api_get "$node" /v1/gitops 2> /dev/null | python3 -c '
import json, sys
config = (json.load(sys.stdin) or {}).get("config") or {}
sys.exit(0 if config.get("repo") == sys.argv[1] else 1)' "$url"
}

# Each node needs git, and must reach the server; the first node starts it.
feature_gitops_configure() {
    local node=$1 port
    gitops_server_ensure || return 1
    port=$(gitops_port) || return 1
    gsh "$node" "command -v git > /dev/null && timeout 30 git ls-remote git://host.lima.internal:$port/soak.git main > /dev/null" || return 1
    if [ -z "${gitops_noted:-}" ]; then
        gitops_noted=1
        # shellcheck disable=SC2016  # backticks are Markdown in the record
        meta deviations+ "The Mac runs \`git daemon\` on 127.0.0.1:$port (the gitops feature), which the guests reach as git://host.lima.internal:$port/soak.git; the cluster's GitOps points at it, polling every $GITOPS_POLL_SECONDS s"
    fi
}

feature_gitops_applied() {
    local start sha step b result outcome=ok detail='' seconds=null
    gitops_server_ensure || return 1
    if ! gitops_configured; then
        printf '[gitops]\nrepo = "%s"\nbranch = "main"\npoll_interval_secs = %s\n' "$(gitops_url)" "$GITOPS_POLL_SECONDS" \
            > "$evidence/gitops/gitops.toml" || return 1
        rel gitops set "$evidence/gitops/gitops.toml" >> "$evidence/gitops/relish.log" 2>&1 || return 1
    fi
    sha=$(gitops_head) || return 1
    start=$(date +%s)
    step=$(meta_get gitops_step)
    b=$(meta_get gitops_b)
    if result=$(gitops_wait "$sha" "${step:-0}" "${b:-present}" "$GITOPS_INITIAL_LIMIT"); then
        seconds=$result
    else
        outcome=failed detail=$result
    fi
    gitops_record initial setup "$start" "$outcome" "$detail" "sha=\"$sha\"" "seconds=$seconds" || return 1
    [ "$outcome" = ok ]
}

# gitops_change INDEX: the cycle's commit; every third deletes soak-git-b
# and the next puts it back.
gitops_change() {
    local index=$1 step b=present deletes=false start sha result outcome=ok detail='' seconds=null
    step=$(( $(meta_get gitops_step) + 1 ))
    if [ $(( index % 3 )) -eq 2 ]; then
        b=absent
        [ "$(meta_get gitops_b)" = absent ] || deletes=true
    fi
    start=$(date +%s)
    if ! sha=$(gitops_step_commit "$step" "$b"); then
        gitops_record commit "c$index-commit" "$start" failed "the commit or the push failed" "step=$step" "b=\"$b\"" \
            "deletes=$deletes"
        return 1
    fi
    gitops_last_sha=$sha
    if result=$(gitops_wait "$sha" "$step" "$b" "$GITOPS_LIMIT"); then
        seconds=$result
    else
        outcome=failed detail=$result
    fi
    gitops_record commit "c$index-commit" "$start" "$outcome" "$detail" "sha=\"$sha\"" "step=$step" "b=\"$b\"" \
        "deletes=$deletes" "seconds=$seconds" || return 1
    [ "$outcome" = ok ] || return 1
    feature_done gitops commit "c$index"
    [ "$deletes" = false ] || feature_done gitops delete "c$index"
}

# gitops_unsigned INDEX: a commit adding a script, with no signature, must
# be refused while the cluster runs the commit before; then revert it.
gitops_unsigned() {
    local index=$1 step b good bad revert start result outcome=ok detail='' refused_after=null seconds=null
    step=$(meta_get gitops_step)
    b=$(meta_get gitops_b)
    good=${gitops_last_sha:-$(gitops_head)}
    start=$(date +%s)
    if ! bad=$(gitops_step_commit "$step" "$b" unsigned); then
        gitops_record unsigned "c$index-unsigned" "$start" failed "the unsigned commit or its push failed"
        return 1
    fi
    if result=$(gitops_wait_refused "$bad" "$good" "$GITOPS_REFUSE_LIMIT"); then
        refused_after=$result
    else
        outcome=failed detail=$result
    fi
    if ! revert=$(gitops_step_commit "$step" "$b"); then
        gitops_record unsigned "c$index-unsigned" "$start" failed "${detail:+$detail; }the revert or its push failed" \
            "sha=\"$bad\"" "refused_after=$refused_after"
        return 1
    fi
    gitops_last_sha=$revert
    if result=$(gitops_wait "$revert" "$step" "$b" "$GITOPS_LIMIT"); then
        seconds=$result
    else
        outcome=failed detail="${detail:+$detail; }the revert didn't run: $result"
    fi
    gitops_record unsigned "c$index-unsigned" "$start" "$outcome" "$detail" "sha=\"$bad\"" "revert=\"$revert\"" \
        "refused_after=$refused_after" "seconds=$seconds" || return 1
    [ "$outcome" = ok ] || return 1
    feature_done gitops unsigned "c$index"
}

feature_gitops_cycle() {
    local index=$1 status=0
    gitops_server_ensure || status=1
    gitops_change "$index" || status=1
    if [ $(( index % 3 )) -eq 1 ]; then gitops_unsigned "$index" || status=1; fi
    return "$status"
}

# A plain cycle waits once; an unsigned one for the commit, the refusal and
# the revert.
feature_gitops_budget() {
    if [ $(( $1 % 3 )) -eq 1 ]; then
        echo $(( 2 * GITOPS_LIMIT + GITOPS_REFUSE_LIMIT + 60 ))
    else
        echo $(( GITOPS_LIMIT + 60 ))
    fi
}

feature_gitops_plan() {
    echo feature:gitops:commit
    if [ $(( $1 % 3 )) -eq 1 ]; then echo feature:gitops:unsigned; fi
    if [ $(( $1 % 3 )) -eq 2 ]; then echo feature:gitops:delete; fi
}

feature_gitops_collect() {
    local directory=$1 kind=$2 node
    mkdir -p "$evidence/gitops" || return 1
    gitops_service drain --dir "$evidence/gitops" --out "$directory" --name gitops --harness "$$" || return 1
    if [ "$kind" = heavy ]; then
        node=$(api_node) || node=
        if [ -n "$node" ]; then
            api_get "$node" /v1/gitops > "$directory/gitops-status.json" 2> /dev/null || rm -f "$directory/gitops-status.json"
        fi
    fi
    gitops_server_ensure
}

feature_gitops_finish() {
    gitops_service stop --dir "$evidence/gitops"
}

# Dropped at setup (feature-layer.sh): GitOps goes off and its apps go. The
# cluster refuses a plain delete of an app GitOps owns, so these are forced.
feature_gitops_teardown() {
    local status=0 log=$evidence/gitops/teardown.log
    mkdir -p "$evidence/gitops" || return 1
    rel gitops disable >> "$log" 2>&1 || status=1
    rel delete soak-git-a --namespace "$GITOPS_NAMESPACE" --force >> "$log" 2>&1 || status=1
    # soak-git-b is absent after a deletion cycle.
    rel delete soak-git-b --namespace "$GITOPS_NAMESPACE" --force >> "$log" 2>&1 || true
    return "$status"
}
