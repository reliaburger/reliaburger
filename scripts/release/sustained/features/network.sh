# shellcheck shell=bash
# Soak feature `network` (the soak coverage plan's chunk B, #2646): namespace
# isolation with allow_from, an egress allowlist and workload-to-workload
# mTLS. network.toml has the apps and what each probe logs;
# soak_features/network.py judges the lines. Sourcing this file defines
# functions and does nothing else.
# shellcheck disable=SC2154 # evidence comes from qualify-sustained.sh

feature_network_want() {
    want+=(soak-net-target=2 soak-net-allowed=3 soak-net-denied=3 soak-egress=3 soak-mtls-a=3 soak-mtls-b=1)
}

# Dropped at setup (feature-layer.sh): every app in network.toml goes.
feature_network_teardown() {
    feature_delete network soak-net/soak-net-target soak-callers/soak-net-allowed soak-callers/soak-net-denied \
        soak-net/soak-egress soak-mtls/soak-mtls-a soak-mtls/soak-mtls-b
}

# At each heavy check, every probe's lines since the last whole read, one
# file per app. The checker drops lines it has already seen, so the reads
# overlap rather than risk a gap.
feature_network_collect() {
    local directory=$1 kind=$2 now since probe app status=0 mark=$evidence/.network-collected
    [ "$kind" = heavy ] || return 0
    now=$(date +%s)
    since=$(network_since "$now" "$(cat "$mark" 2>/dev/null)")
    for probe in soak-callers/soak-net-allowed soak-callers/soak-net-denied soak-net/soak-egress \
        soak-mtls/soak-mtls-a soak-mtls/soak-mtls-b; do
        app=${probe#*/}
        rel logs "$app" --namespace "${probe%/*}" --since "$since" --tail 50000 \
            > "$directory/network-$app.log" 2> "$directory/network-$app.err" || status=1
    done
    [ "$status" -ne 0 ] || echo "$now" > "$mark"
    return "$status"
}

# network_since NOW LAST: where a read starts. Two minutes before the last
# whole read (LAST), so a line a node wrote late still arrives; 15 minutes
# back the first time; never more than an hour back, so one read stays
# small however long the reads failed.
network_since() {
    local now=$1 last=$2 since
    if [ -z "$last" ]; then since=$(( now - 900 )); else since=$(( last - 120 )); fi
    [ "$since" -ge $(( now - 3600 )) ] || since=$(( now - 3600 ))
    echo "$since"
}
