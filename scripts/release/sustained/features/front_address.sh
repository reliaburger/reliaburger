# shellcheck shell=bash
# shellcheck disable=SC2154,SC2034  # vm, address, down, avoid, evidence and feature_checks_dir are qualify-sustained.sh's
# The failover ingress address's hooks (#2109, group 7 of the failover
# address plan; soak_features/front_address.py says what the checker
# proves). Sourcing this file defines functions and does nothing else.
#
# At setup the harness declares `soak-front` on the VMs' own segment and
# waits for a node to hold it and for it to answer. The VMs share Lima's
# user-v2 network, which carries ARP and gratuitous ARP between guests but
# not to the host, so the prober runs in a guest that doesn't hold the
# address, never on the host.
#
# Each cycle's slot moves the address: on even cycles with `relish addresses
# move` (the graceful handover a cordon or a stop makes), on odd ones by
# killing the holder's Bun with SIGKILL, inside a fault window the soak
# settles like its own bun-kill. Each move appends one line to
# $evidence/front_address/moves.txt:
#
#   EPOCH move kind=move|kill from=NODE to=NODE|- prober=NODE requests=N \
#       answered=N gap_ms=N|- holders=K ok|fail DETAIL

# Seconds the prober runs: before the move, and in all.
front_address_lead=5
front_address_probe_seconds=40
# How long the setup waits for a holder that answers.
front_address_setup_wait=120
# The longest gap between answers, in ms, after a move by hand and after a
# kill: soak_features/front_address.py's MOVE_BUDGET_MS and KILL_BUDGET_MS.
front_address_move_budget_ms=10000
front_address_kill_budget_ms=15000
# Seconds between a read that finds two nodes with the address and the
# read that confirms it: a handover in flight isn't two holders.
front_address_confirm_after=2
front_address_helper() { python3 "$feature_checks_dir/front_address.py" "$@"; }

# The address, `A.B.C.D/P`, once the setup has picked it.
front_address_network() { cat "$evidence/front_address/network" 2>/dev/null; }
front_address_ip() { local network; network=$(front_address_network); echo "${network%/*}"; }

# Each node's own address with its prefix, as its guest shows it.
front_address_interfaces() {
    local node
    for node in 1 2 3; do
        gsh "$node" "ip -o -4 addr show | awk -v a='${address[node]}' '{ split(\$4, p, \"/\"); if (p[1] == a) print \$4 }'" \
            2>/dev/null | head -n 1
    done
}

# The node index that holds soak-front, from an up node's /v1/addresses,
# or nothing. Keeps the answer in FILE.
front_address_holder() {
    local file=$1 node holder
    for node in 1 2 3; do
        [ "${down[node]:-0}" = 0 ] || continue
        api_get "$node" /v1/addresses > "$file" 2>/dev/null || continue
        holder=$(front_address_helper holder "$file")
        [ -n "$holder" ] || return 0
        node_index "$holder" || true
        return 0
    done
}

# One read of every node that's up, all at once, so a handover can't look
# like two holders because one node was read before it and another after:
# `NODE yes|no`, whether the address is on one of its interfaces.
front_address_read_interfaces() {
    local node ip reads pids=()
    ip=$(front_address_ip)
    reads=$(mktemp -d "$evidence/front_address/.reads.XXXXXX") || return 1
    for node in 1 2 3; do
        [ "${down[node]:-0}" = 0 ] || continue
        { gsh "$node" "ip -o addr show to $ip" > "$reads/$node" 2>/dev/null && touch "$reads/$node.ok"; } &
        pids+=($!)
    done
    [ "${#pids[@]}" -eq 0 ] || wait "${pids[@]}"
    for node in 1 2 3; do
        [ -f "$reads/$node.ok" ] || continue
        if [ -s "$reads/$node" ]; then echo "${vm[node]} yes"; else echo "${vm[node]} no"; fi
    done
    rm -rf "$reads"
}

# The nodes with the address, as front_address_read_interfaces prints them.
# A read with two is read again front_address_confirm_after seconds later,
# and only the second counts; the first is kept as a `#` line.
front_address_on_interfaces() {
    local first
    first=$(front_address_read_interfaces)
    if [ "$(grep -c ' yes$' <<< "$first")" -le 1 ]; then
        printf '%s\n' "$first"
        return 0
    fi
    printf '# first read: %s\n' "$(tr '\n' ',' <<< "$first")"
    sleep "$front_address_confirm_after"
    front_address_read_interfaces
}

# The script a guest prober runs: a plain HTTP request to the address every
# 250 ms for SECONDS, one `EPOCH_MS HTTP_CODE` line each (000 for none).
front_address_probe_script() {
    # shellcheck disable=SC2016  # the guest's shell expands it
    printf 'end=$(( $(date +%%s) + %s )); while [ "$(date +%%s)" -lt "$end" ]; do echo "$(date +%%s%%3N) $(curl -s -o /dev/null -w %%{http_code} --max-time 1 http://%s/)"; sleep 0.25; done\n' \
        "$1" "$(front_address_ip)"
}

# An up node other than HOLDER, to probe from.
front_address_prober() {
    local node
    for node in 1 2 3; do
        [ "$node" != "$1" ] && [ "${down[node]:-0}" = 0 ] && { echo "$node"; return 0; }
    done
    return 1
}

# Declare soak-front once, then wait for a holder and for a prober to get
# an answer from it.
feature_front_address_applied() {
    local directory=$evidence/front_address network interfaces holder prober deadline
    mkdir -p "$directory" || return 1
    if [ ! -s "$directory/network" ]; then
        # The staged install removes its staged-front; one it left behind
        # goes now, or its findings would land on the soak's own report.
        front_address_holder "$directory/before-setup.json" > /dev/null
        if front_address_helper declared --name staged-front "$directory/before-setup.json"; then
            rel addresses remove staged-front > "$directory/remove-staged.log" 2>&1 || return 1
        fi
        # shellcheck disable=SC2207  # ADDRESS/PREFIX words, no globs
        interfaces=($(front_address_interfaces))
        network=$(front_address_helper pick ${interfaces[@]+"${interfaces[@]}"} \
            --listing "$directory/before-setup.json") || return 1
        printf '[address.soak-front]\nnetwork = "%s"\nserves = "ingress"\n' "$network" > "$directory/address.toml"
        # Written before the apply, so a teardown after an apply that
        # committed and then failed still removes it.
        echo "$network" > "$directory/network"
        rel apply -f "$directory/address.toml" > "$directory/apply.log" 2>&1 || return 1
        meta notes+ "The failover address soak-front is $network, on the VMs' user-v2 segment; a guest probes it"
    fi
    deadline=$(( $(date +%s) + front_address_setup_wait ))
    while [ "$(date +%s)" -lt "$deadline" ]; do
        holder=$(front_address_holder "$directory/setup-listing.json")
        if [ -n "$holder" ] && prober=$(front_address_prober "$holder") \
                && gsh "$prober" "curl -s -o /dev/null --max-time 2 http://$(front_address_ip)/" > /dev/null 2>&1; then
            event --phase feature:front_address:setup --verdict ok --detail "$(front_address_network) on ${vm[holder]}, answering ${vm[prober]}"
            return 0
        fi
        sleep 3
    done
    echo "soak-front had no holder that answers within $front_address_setup_wait s" >&2
    return 1
}

# One move: by hand on even cycles, a SIGKILL of the holder's Bun on odd.
feature_front_address_cycle() {
    local index=$1 kind=move directory holder prober probe_pid before after to=- verdict=ok detail=
    local requests answered gap holders started budget
    [ $(( index % 2 )) -eq 0 ] || kind='kill'
    directory=$evidence/front_address/$kind-$index
    mkdir -p "$directory" || return 1
    holder=$(front_address_holder "$directory/before.json")
    if [ -z "$holder" ]; then
        event --phase "feature:front_address:$kind" --verdict fail --detail "cycle $index: soak-front has no holder"
        return 0
    fi
    if ! prober=$(front_address_prober "$holder"); then
        event --phase "feature:front_address:$kind" --verdict skip --detail "cycle $index: no node up to probe from"
        return 0
    fi
    started=$(date +%s)
    gsh "$prober" "$(front_address_probe_script "$front_address_probe_seconds")" > "$directory/probe.txt" 2>&1 &
    probe_pid=$!
    sleep "$front_address_lead"
    if [ "$kind" = move ]; then
        rel addresses move soak-front > "$directory/move.log" 2>&1 \
            || { verdict=fail; detail="relish addresses move failed"; }
    else
        open_window front-address-kill
        avoid=$holder
        before=$(main_pid "$holder")
        kill_bun "$holder"
        event --phase fault:front-address-kill --target "${vm[holder]}" --command 'kill -9 MainPID'
    fi
    wait "$probe_pid" || true
    if [ "$kind" = kill ]; then
        # On probation: a kill that doesn't settle is recorded, not an
        # open failure of the soak.
        settle fault:front-address-kill 300 probation || true
        event --phase effect:front-address-kill --target "${vm[holder]}" --detail "MainPID $before -> $(main_pid "$holder")"
        avoid=0
    fi
    after=$(front_address_holder "$directory/after.json")
    [ -z "$after" ] || to=${vm[after]}
    front_address_on_interfaces > "$directory/holders.txt"
    holders=$(grep -c ' yes$' "$directory/holders.txt" || true)
    read -r requests answered gap <<< "$(front_address_helper probe "$directory/probe.txt")"
    budget=$front_address_move_budget_ms
    [ "$kind" = move ] || budget=$front_address_kill_budget_ms
    if [ "$verdict" = ok ]; then
        if [ "${answered:-0}" -eq 0 ]; then
            verdict=fail; detail="nothing answered the prober"
        elif [ "${gap:--}" = - ] || [ "$gap" -gt "$budget" ]; then
            verdict=fail; detail="the longest gap, ${gap:--} ms, is over the $(( budget / 1000 )) s budget"
        elif [ -z "$after" ]; then
            verdict=fail; detail="no node holds the address after the $kind"
        elif [ "$holders" != 1 ]; then
            verdict=fail; detail="$holders nodes have the address on an interface"
        elif [ "$kind" = move ] && [ "${after:-}" = "$holder" ]; then
            verdict=fail; detail="the address stayed on ${vm[holder]}"
        fi
    fi
    printf '%s move kind=%s from=%s to=%s prober=%s requests=%s answered=%s gap_ms=%s holders=%s %s %s\n' \
        "$started" "$kind" "${vm[holder]}" "$to" "${vm[prober]}" "${requests:-0}" "${answered:-0}" "${gap:--}" \
        "${holders:-0}" "$verdict" "${detail:-answered again after the $kind}" >> "$evidence/front_address/moves.txt"
    if [ "$verdict" = ok ]; then
        feature_done front_address "$kind" "cycle $index: ${vm[holder]} -> $to, longest gap ${gap:--} ms from ${vm[prober]}"
    else
        event --phase "feature:front_address:$kind" --verdict fail --detail "cycle $index: ${vm[holder]}: $detail"
    fi
}

# The slot's budget (feature-layer.sh): the probe, the kill's settle and a
# minute.
feature_front_address_budget() { echo $(( front_address_probe_seconds + 300 + 60 )); }

feature_front_address_plan() {
    if [ $(( $1 % 2 )) -eq 0 ]; then echo feature:front_address:move; else echo feature:front_address:kill; fi
}

# Dropped at setup (feature-layer.sh): remove the address, if it went in.
# A failed remove is fine only when the address isn't declared.
feature_front_address_teardown() {
    local directory=$evidence/front_address
    [ -s "$directory/network" ] || return 0
    rel addresses remove soak-front > "$directory/remove.log" 2>&1 && return 0
    front_address_holder "$directory/teardown.json" > /dev/null
    [ -s "$directory/teardown.json" ] && ! front_address_helper declared "$directory/teardown.json"
}

# At every settle and heavy check: the moves so far, the cluster's listing
# and which nodes have the address on an interface.
feature_front_address_collect() {
    local directory=$1
    [ -s "$evidence/front_address/network" ] || return 0
    [ ! -f "$evidence/front_address/moves.txt" ] || cp "$evidence/front_address/moves.txt" "$directory/front-address-moves.txt"
    front_address_holder "$directory/front-address.json" > /dev/null
    front_address_on_interfaces > "$directory/front-address-holders.txt"
}
