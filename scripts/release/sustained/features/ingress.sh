# shellcheck shell=bash
# The ingress feature (the soak coverage plan's chunk D, #2646): WebSockets,
# streaming and blue-green deploys through node 1's ingress, while the soak's
# faults run. Sourcing this file defines functions and does nothing else.
#
# Two apps, each in its own manifest that only these hooks apply:
#
#   soak-ws          podinfo, 2 replicas, rolling, route ws.soak.localhost
#                    with websocket = true
#   soak-bluegreen   busybox httpd, 2 replicas, blue-green, route
#                    bg.soak.localhost, answering "soak-bluegreen VERSION";
#                    both replicas on node 3 (node label soak-bluegreen),
#                    since a cluster rolls one node at a time, so two nodes
#                    would serve two versions for a whole node's rollout
#
# They aren't in a features/ingress.toml, which the soak applies again at
# every generation: that apply would roll soak-bluegreen forward again after
# each rollback, and roll both apps inside the deploy-kill window. Here their
# versions move only in this feature's cycle slot, outside fault windows.
#
# soak_ingress_probe.py runs on the host from the setup to the end: a
# WebSocket echo, a blue-green poller and a stream every two minutes, all
# through the ingress forward. Its files are under $evidence/ingress. Each
# cycle slot rolls soak-ws, then switches soak-bluegreen: forward on even
# cycles, `relish rollback` on odd ones, and on cycle 2 a green whose health
# check never passes, which must never take traffic and is rolled back.
# soak_features/ingress.py judges what the probe saw.
#
# The harness sets evidence, repository, ingress_port, duration and quiet_tail.
# shellcheck disable=SC2154

ingress_probe() { python3 "$repository/scripts/release/soak_ingress_probe.py" "$@"; }

feature_ingress_configure() {
    [ "$1" -eq 3 ] || return 0
    settings+=('node.labels.soak-bluegreen="yes"')
    # shellcheck disable=SC2016  # backticks are Markdown in the record
    meta deviations+ 'node.toml `[node.labels] soak-bluegreen` = "yes" on node 3, to keep both soak-bluegreen replicas (the ingress feature) on one node'
}

# The manifests. VERSION is gN; a blue-green VERSION gN-bad never writes the
# file its health check asks for.
ingress_ws_manifest() {
    [[ $1 =~ ^g[0-9]+$ ]] || return 1
    sed "s/@VERSION@/$1/" <<'TOML'
[app.soak-ws]
image = "ghcr.io/stefanprodan/podinfo@sha256:ec73780a8425f59ea49f5bc8cdff0d598805a224fbaa1f86c67a244f250fa9da"
command = ["./podinfo", "--port=9898"]
port = 9898
replicas = 2
memory = "16Mi-64Mi"
env = { SOAK_INGRESS_VERSION = "@VERSION@" }

[app.soak-ws.health]
path = "/readyz"
interval = 2
timeout = 1

[app.soak-ws.ingress]
host = "ws.soak.localhost"
path = "/"
websocket = true

[app.soak-ws.deploy]
strategy = "rolling"
drain_timeout = "5s"
health_timeout = "60s"
TOML
}

ingress_bg_manifest() {
    [[ $1 =~ ^g[0-9]+(-bad)?$ ]] || return 1
    sed "s/@VERSION@/$1/" <<'TOML'
[app.soak-bluegreen]
image = "public.ecr.aws/docker/library/busybox@sha256:9532d8c39891ca2ecde4d30d7710e01fb739c87a8b9299685c63704296b16028"
command = ["/bin/sh", "-c", '''
trap 'exit 0' TERM
mkdir -p /srv/bg
echo "soak-bluegreen $SOAK_BG_VERSION" > /srv/bg/index.html
case $SOAK_BG_VERSION in *-bad) ;; *) echo ok > /srv/bg/health ;; esac
/bin/busybox httpd -f -p 8080 -h /srv/bg &
wait
''']
port = 8080
replicas = 2
memory = "4Mi-16Mi"
env = { SOAK_BG_VERSION = "@VERSION@" }

[app.soak-bluegreen.health]
path = "/health"
interval = 1
timeout = 1

[app.soak-bluegreen.ingress]
host = "bg.soak.localhost"
path = "/"

[app.soak-bluegreen.placement]
required = ["soak-bluegreen=yes"]

[app.soak-bluegreen.deploy]
strategy = "blue-green"
drain_timeout = "5s"
health_timeout = "20s"
auto_rollback = true
TOML
}

# ingress_wait SECONDS: how long a wait in the cycle slot may be, bounded by
# what's left of the slot's budget, and never under 15 s, so a step the slot
# starts late still gets a fair look (feature_wait, feature-layer.sh).
ingress_wait() {
    local seconds
    seconds=$(feature_wait "$1")
    echo $(( seconds < 15 ? 15 : seconds ))
}

# The slot rolls soak-ws, then switches soak-bluegreen: each a minute in a
# good cycle, the slowest waits above in a bad one.
feature_ingress_budget() { echo 360; }

# ingress_version ws|bg: the highest version number used so far (metadata,
# so a resumed run carries on). ingress_next ws|bg: the next one, recorded.
ingress_version() {
    local value
    value=$(meta_get "ingress_$1_version")
    echo "${value:-0}"
}
ingress_next() {
    local value
    value=$(( $(ingress_version "$1") + 1 ))
    meta "ingress_$1_version" "json:$value"
    echo "$value"
}

# ingress_apply ws|bg VERSION [TIMEOUT]: apply the app's manifest at VERSION
# and wait for its rollout; relish's exit status (1: not ready in time, or
# the rollout failed).
ingress_apply() {
    local app=$1 version=$2 file status=0
    file=$evidence/ingress/$app-$version.toml
    "ingress_${app}_manifest" "$version" > "$file" || return 5
    printf '%s apply %s %s\n' "$(date -u +%H:%M:%S)" "$app" "$version" >> "$evidence/ingress/relish.log"
    rel apply --wait --timeout "${3:-$(ingress_wait 180)s}" -f "$file" >> "$evidence/ingress/relish.log" 2>&1 || status=$?
    return "$status"
}

ingress_rollback() {
    printf '%s rollback soak-bluegreen\n' "$(date -u +%H:%M:%S)" >> "$evidence/ingress/relish.log"
    rel rollback soak-bluegreen >> "$evidence/ingress/relish.log" 2>&1
}

# Start the probe unless it's running. It stops itself when this harness
# process ($$) goes, so a harness that dies can't leave it behind.
ingress_probe_ensure() {
    local directory=$evidence/ingress tries=0
    mkdir -p "$directory"
    if ingress_probe alive --dir "$directory"; then return 0; fi
    python3 "$repository/scripts/release/soak_ingress_probe.py" run --dir "$directory" --port "$ingress_port" \
        --evidence "$evidence" --parent "$$" --max-seconds $(( ${duration:-0} + ${quiet_tail:-0} + 21600 )) \
        < /dev/null >> "$directory/probe.log" 2>&1 &
    while ! ingress_probe alive --dir "$directory"; do
        tries=$(( tries + 1 ))
        [ "$tries" -lt 50 ] || return 1
        sleep 0.2
    done
}

# Ask the probe for a request every 200 ms while a switch runs.
ingress_fast() {
    if [ "$1" -gt 0 ]; then
        echo $(( $(date +%s) + $1 )) > "$evidence/ingress/fast-until"
    else
        rm -f "$evidence/ingress/fast-until"
    fi
}

# Wait up to SECONDS until soak-bluegreen runs exactly its two replicas:
# blue has gone once a switch is over.
ingress_bg_settled() {
    local deadline=$(( $(date +%s) + $1 ))
    until instances_json 2> /dev/null | python3 -c '
import json, sys
mine = [i for i in json.load(sys.stdin) if i.get("app_name") == "soak-bluegreen"]
sys.exit(0 if sum(1 for i in mine if i.get("state") == "running") == 2
         and all(i.get("state") in ("running", "stopped", "failed") for i in mine) else 1)'; do
        [ "$(date +%s)" -lt "$deadline" ] || return 1
        sleep 2
    done
}

# ingress_record KIND ID START STATUS DETAIL ARGS...: the action for the
# checker, and on success the inventory item.
ingress_record() {
    local kind=$1 id=$2 start=$3 status=$4 detail=$5 outcome=ok
    shift 5
    [ "$status" -eq 0 ] || outcome=failed
    ingress_probe action --dir "$evidence/ingress" --kind "$kind" --id "$id" --start "$start" \
        --end "$(date +%s)" --outcome "$outcome" ${detail:+--detail "$detail"} "$@" || return 1
    [ "$status" -eq 0 ] || return 1
    feature_done ingress "$kind" "$id"
}

ingress_ws_roll() {
    local id=c$1-ws version start status=0 detail=
    version=g$(ingress_next ws)
    start=$(date +%s)
    ingress_apply ws "$version" || { status=$?; detail="relish apply --wait exited $status"; }
    ingress_record ws-roll "$id" "$start" "$status" "$detail" --to "$version"
}

ingress_bg_forward() {
    local id=c$1-bg version from start status=0 detail=
    version=g$(ingress_next bg)
    from=$(ingress_probe version --dir "$evidence/ingress")
    ingress_fast 600
    start=$(date +%s)
    ingress_apply bg "$version" || { status=$?; detail="relish apply --wait exited $status"; }
    if [ "$status" -eq 0 ] && ! ingress_probe wait-version --dir "$evidence/ingress" --is "$version" --timeout "$(ingress_wait 60)" > /dev/null; then
        status=1; detail="the ingress didn't answer $version steadily within 60 s"
    fi
    ingress_fast 0
    ingress_record bg-switch "$id" "$start" "$status" "$detail" --direction forward --from "$from" --to "$version"
}

ingress_bg_rollback() {
    local id=c$1-bg from to='' start status=0 detail=
    from=$(ingress_probe version --dir "$evidence/ingress")
    ingress_fast 600
    start=$(date +%s)
    ingress_rollback || { status=$?; detail="relish rollback exited $status"; }
    if [ "$status" -eq 0 ] && ! to=$(ingress_probe wait-version --dir "$evidence/ingress" --not "$from" --timeout "$(ingress_wait 120)"); then
        status=1; detail="the ingress still answered $from 120 s after the rollback"
    fi
    if [ "$status" -eq 0 ] && ! ingress_bg_settled "$(ingress_wait 120)"; then
        status=1; detail="soak-bluegreen didn't settle to its 2 replicas within 120 s"
    fi
    ingress_fast 0
    ingress_record bg-switch "$id" "$start" "$status" "$detail" --direction rollback --from "$from" ${to:+--to "$to"}
}

# A green whose health check never passes: the rollout must fail with blue
# still serving, and `relish rollback` clears the failed rollout.
ingress_bad_green() {
    local id=c$1-bad version from to='' start status=0 applied=0 detail=
    version=g$(ingress_next bg)-bad
    from=$(ingress_probe version --dir "$evidence/ingress")
    ingress_fast 600
    start=$(date +%s)
    ingress_apply bg "$version" 120s || applied=$?
    case $applied in
        1) ;;
        0) status=1; detail="the bad green $version rolled out" ;;
        *) status=1; detail="relish apply --wait exited $applied" ;;
    esac
    if ! ingress_rollback; then status=1; detail="${detail:+$detail; }relish rollback failed"; fi
    if ! to=$(ingress_probe wait-version --dir "$evidence/ingress" --not "$version" --stable 10 --timeout "$(ingress_wait 120)"); then
        status=1; detail="${detail:+$detail; }no steady good version within 120 s of the rollback"
    fi
    if ! ingress_bg_settled "$(ingress_wait 120)"; then status=1; detail="${detail:+$detail; }soak-bluegreen didn't settle to its 2 replicas"; fi
    ingress_fast 0
    ingress_record bad-green "$id" "$start" "$status" "$detail" --bad "$version" --from "$from" ${to:+--to "$to"}
}

# What cycle INDEX does to soak-bluegreen.
ingress_bg_kind() {
    if [ "$1" -eq 2 ]; then
        echo bad-green
    elif [ $(( $1 % 2 )) -eq 1 ]; then
        echo rollback
    else
        echo forward
    fi
}

feature_ingress_applied() {
    mkdir -p "$evidence/ingress"
    ingress_apply ws "g$(ingress_version ws)" 300s || return 1
    ingress_apply bg "g$(ingress_version bg)" 300s || return 1
    ingress_probe_ensure
}

feature_ingress_cycle() {
    local status=0
    ingress_probe_ensure || status=1
    ingress_ws_roll "$1" || status=1
    case $(ingress_bg_kind "$1") in
        forward) ingress_bg_forward "$1" || status=1 ;;
        rollback) ingress_bg_rollback "$1" || status=1 ;;
        bad-green) ingress_bad_green "$1" || status=1 ;;
    esac
    return "$status"
}

feature_ingress_plan() {
    echo feature:ingress:ws-roll
    if [ "$(ingress_bg_kind "$1")" = bad-green ]; then
        echo feature:ingress:bad-green
    else
        echo feature:ingress:bg-switch
    fi
}

feature_ingress_collect() {
    ingress_probe drain --dir "$evidence/ingress" --out "$1" --harness "$$" || return 1
    ingress_probe_ensure
}

feature_ingress_finish() {
    ingress_probe stop --dir "$evidence/ingress"
}

# Dropped at setup (feature-layer.sh), after the finish has stopped the
# probe: both apps go, so a failed rollout doesn't fail the soak's own checks.
feature_ingress_teardown() {
    feature_delete ingress soak-ws soak-bluegreen
}
