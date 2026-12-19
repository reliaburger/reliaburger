# shellcheck shell=bash
# shellcheck disable=SC2154  # relish, evidence, home and repository are qualify-staged-install.sh's
# shellcheck disable=SC2016  # backquotes in check names are Markdown
# The staged install's failover address step (#2109, group 7 of the
# failover address plan): declare an address on the quickstart VMs' own
# segment, see a node take it and answer on it, move it by hand, see the
# next node answer, and remove it, so a soak bootstrapped from this install
# starts without it.
#
# The VMs share Lima's user-v2 network, which carries ARP between guests
# but not to the host, so each request comes from a guest that doesn't
# hold the address, never from the host. New in 0.4.0, so on probation.
# shellcheck disable=SC2034  # qualify-staged-install.sh reads it
probation=true

front_name=staged-front
front_helper=$repository/scripts/release/soak_features/front_address.py
front_row='Failover ingress address'

# Run a command as root in one quickstart VM, for at most 60 s: perl's
# alarm outlives the exec, and macOS has no `timeout`. The guest gets no
# stdin: `limactl shell` forwards it over ssh, so inside the `while read`
# loop over the nodes the first call ate the rest of the list, and the step
# saw one VM (#3022).
front_guest() {
    local vm=$1
    shift
    LIMA_HOME=$home/lima perl -e 'alarm shift; exec @ARGV or die "exec: $!\n"' 60 \
        "$front_limactl" shell --workdir / "$vm" sudo bash -c "$*" < /dev/null
}

# The holder in `relish addresses -o json`, or nothing.
front_holder() {
    "$relish" -o json addresses > "$evidence/front-addresses.json" 2>>"$evidence/tour.log" || return 0
    python3 "$front_helper" holder --name "$front_name" "$evidence/front-addresses.json"
}

# Wait up to SECONDS for a holder other than NOT (may be empty); print it.
front_wait_holder() {
    local not=$1 deadline=$(( $(date +%s) + $2 )) holder
    while [ "$(date +%s)" -lt "$deadline" ]; do
        holder=$(front_holder)
        if [ -n "$holder" ] && [ "$holder" != "$not" ]; then echo "$holder"; return 0; fi
        sleep 2
    done
    return 1
}

# A VM that isn't HOLDER.
front_prober() {
    local vm
    for vm in "${front_vms[@]}"; do
        [ "$vm" = "$1" ] || { echo "$vm"; return 0; }
    done
    return 1
}

# Whether the address gives any HTTP answer to a request from a VM that
# doesn't hold it, within SECONDS.
front_answers() {
    local holder=$1 deadline=$(( $(date +%s) + $2 )) prober
    prober=$(front_prober "$holder") || return 1
    while [ "$(date +%s)" -lt "$deadline" ]; do
        if front_guest "$prober" "curl -s -o /dev/null --max-time 2 http://${front_network%/*}/" >/dev/null 2>&1; then
            return 0
        fi
        sleep 1
    done
    return 1
}

front_address_step() {
    local state vm node_address interfaces=() first second moved
    # The tour runs under `set -e` and pipefail: nothing here may end it.
    front_limactl=$(find "$home/tools" -path '*/bin/limactl' -type f 2>/dev/null | head -n 1) || true
    state=$(find "$home/clusters" -name state.json -type f 2>/dev/null | head -n 1) || true
    front_vms=()
    if [ -n "$state" ]; then
        while IFS=' ' read -r vm node_address; do
            front_vms+=("$vm")
            interfaces+=("$( { front_guest "$vm" "ip -o -4 addr show" 2>/dev/null || true; } \
                | awk -v a="$node_address" '{ split($4, p, "/"); if (p[1] == a) print $4 }' | head -n 1)")
        done < <(python3 -c 'import json, sys
for node in json.load(open(sys.argv[1]))["nodes"]:
    print(node["name"], node.get("address") or "-")' "$state")
    fi
    # Clear of anything already declared (a soak's soak-front, on a kept
    # cluster).
    "$relish" -o json addresses > "$evidence/front-addresses.json" 2>>"$evidence/tour.log" || true
    if [ -z "$front_limactl" ] || [ "${#front_vms[@]}" -lt 2 ] \
            || ! front_network=$(python3 "$front_helper" pick ${interfaces[@]+"${interfaces[@]}"} \
                --listing "$evidence/front-addresses.json"); then
        feature_check "$front_row" 'a declared address comes up and answers' FAIL \
            "no limactl, fewer than two VMs, or no node address to pick beside (${interfaces[*]:-none})"
        return 0
    fi
    printf '[address.%s]\nnetwork = "%s"\nserves = "ingress"\n' "$front_name" "$front_network" \
        > "$evidence/front-address.toml"

    if ! step 'declare a failover address' apply -f "$evidence/front-address.toml"; then
        feature_check "$front_row" 'a declared address comes up and answers' FAIL "relish apply refused $front_network"
        return 0
    fi
    if first=$(front_wait_holder '' 90) && front_answers "$first" 30; then
        feature_check "$front_row" 'a declared address comes up and answers' PASS "$front_network on $first"
    else
        feature_check "$front_row" 'a declared address comes up and answers' FAIL \
            "$front_network: holder ${first:-none} within 90 s, or no answer from another VM within 30 s"
        front_remove
        return 0
    fi

    if step 'move the failover address' addresses move "$front_name" \
            && second=$(front_wait_holder "$first" 30) && front_answers "$second" 30; then
        moved=PASS
    else
        moved=FAIL
    fi
    feature_check "$front_row" '`relish addresses move` hands it to another node, which answers' "$moved" \
        "$first -> ${second:-none}"
    front_remove
}

# Remove the address and wait for it to go, so a soak that keeps this
# cluster starts without it.
front_remove() {
    local deadline=$(( $(date +%s) + 60 ))
    if ! step 'remove the failover address' addresses remove "$front_name"; then
        feature_check "$front_row" '`relish addresses remove` takes it away' FAIL 'the command failed'
        return 0
    fi
    while [ "$(date +%s)" -lt "$deadline" ]; do
        "$relish" -o json addresses > "$evidence/front-addresses.json" 2>>"$evidence/tour.log" \
            && ! python3 "$front_helper" declared --name "$front_name" "$evidence/front-addresses.json" \
            && { feature_check "$front_row" '`relish addresses remove` takes it away' PASS; return 0; }
        sleep 2
    done
    feature_check "$front_row" '`relish addresses remove` takes it away' FAIL "still listed after 60 s"
}

front_address_step
