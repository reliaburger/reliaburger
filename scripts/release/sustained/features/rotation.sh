# shellcheck shell=bash
# shellcheck disable=SC2154  # evidence, home, schedule, ca, vm, down, api_port, window_label and repository are the harness's
# The soak's rotation feature (the soak coverage plan's chunk G, #2646): the
# Node CA, the Workload CA and the workload JWT signing key, each rotated
# once a tier. Sourcing this file defines functions and nothing else;
# soak_features/rotation.py judges what they observe and says what each
# line in rotation/observations.log means.
#
# It adds no workloads. It leans on chunk B's mTLS pair (network.toml),
# which builds a new TLS context from its identity files for every
# connection, so a two-CA ca.pem or a renewed certificate is used at once.
#
# The schedule, by cycle slot (outside fault windows, as every feature slot):
#
#   compressed (fast tiers)  0: JWT key   1: Workload CA   2: Node CA
#   full (finals)            0: JWT key   1: Node CA       2: Workload CA
#
# A Node CA rotation polls its finalise in the slot (60 s compressed, 180 s
# full), then at every heavy check outside a window until it lands. A
# Workload CA's finalise is refused for the hour its old leaves may live, so
# a final finalises it a cycle later (or at the first heavy check after the
# hour). A fast tier usually ends first; when it doesn't, the finalise can
# land only while a read can still follow it (rotation_read_follows). The
# old JWT key verifies for 75 minutes, so only a final sees it retired. Each heavy check reads every node's served
# API certificate (once the Node CA has rotated), each soak-mtls instance's
# certificate, ca.pem and tokens, every node's JWKS, and presents an API
# token from before the JWT rotation to every node.
#
# The root CA backup and the age identity that opens it are the ones the
# quickstart wrote and printed (bootstrap.log). Tokens stay in the isolated
# home ($home/soak-rotation, mode 0700), never in the evidence.

rotation_public() { printf '%s/rotation' "$evidence"; }
rotation_private() { printf '%s/soak-rotation' "$home"; }
rotation_checker() { python3 "$repository/scripts/release/soak_features/rotation.py" "$@"; }
rotation_note() { printf '%s\n' "$@" >> "$(rotation_public)/observations.log"; }
# A command's output on one line, for an observation's detail.
rotation_one_line() { printf '%s' "$1" | tr '\n' ' ' | cut -c1-400; }

# The cycle whose slot starts each rotation: jwt, node or workload.
rotation_due() {
    case $schedule:$1 in
        *:jwt) echo 0 ;;
        compressed:workload) echo 1 ;;
        compressed:node) echo 2 ;;
        *:node) echo 1 ;;
        *:workload) echo 2 ;;
    esac
}

# A read counts against a finalise only once the workloads have had a minute
# to pick the new bundle up (soak_features/rotation.py's
# SETTLE_AFTER_FINALISE), so a finalise needs this long before the soak's
# last heavy check, which runs once its time ($end, plus a final's quiet
# tail) is up.
ROTATION_READ_AFTER=90

# Whether a finalise now would still be followed by a read that counts. A
# finalise a minute before a fast tier ended left the lane nothing to read
# (#3228); one not tried stays owed only once its window has passed.
rotation_read_follows() {
    [ -n "${end:-}" ] || return 0
    [ $(( $(date +%s) + ROTATION_READ_AFTER )) -le $(( end + ${quiet_tail:-0} )) ]
}

# How long a slot waits for a finalise to be accepted, in seconds.
rotation_wait() { if [ "$schedule" = compressed ]; then echo 60; else echo 180; fi; }

feature_rotation_plan() {
    local index=$1 items=()
    [ "$index" -ne "$(rotation_due jwt)" ] || items+=(feature:rotation:rotate-jwt)
    [ "$index" -ne "$(rotation_due workload)" ] || items+=(feature:rotation:rotate-workload)
    [ "$index" -ne "$(rotation_due node)" ] || items+=(feature:rotation:rotate-node feature:rotation:finalise-node)
    if [ "$schedule" != compressed ]; then
        [ "$index" -ne $(( $(rotation_due workload) + 1 )) ] || items+=(feature:rotation:finalise-workload)
        [ "$index" -ne $(( $(rotation_due jwt) + 2 )) ] || items+=(feature:rotation:retire-jwt)
    fi
    if [ "${#items[@]}" -gt 0 ]; then echo "${items[@]}"; fi
}

feature_rotation_applied() {
    mkdir -p "$(rotation_public)" "$(rotation_private)" || return 1
    chmod 700 "$(rotation_private)"
    [ -f "$(rotation_public)/started" ] || date +%s > "$(rotation_public)/started"
}

# The root CA backup and the identity that opens it, one a line: as the
# quickstart printed them, else where it writes them.
rotation_root_backup() {
    local identities
    [ -f "$evidence/bootstrap.log" ] && rotation_checker printed-backup "$evidence/bootstrap.log" && return 0
    identities=("$home"/root-backup-keys/root-*.age-identity)
    [ -f "$home/clusters/laptop/security/root-ca-backup.age" ] && [ "${#identities[@]}" -eq 1 ] \
        && [ -f "${identities[0]}" ] || return 1
    printf '%s\n%s\n' "$home/clusters/laptop/security/root-ca-backup.age" "${identities[0]}"
}

# The certificates NODE's API serves, as an s_client transcript.
rotation_served_chain() {
    local node=$1
    with_timeout 20 openssl s_client -connect "127.0.0.1:$(( api_port + node - 1 ))" -servername "${vm[node]}" \
        -showcerts < /dev/null 2> /dev/null
}

# The fingerprint of the CA ROLE signs with now: the Node CA a node's API
# presents, or the first Workload CA in soak-mtls-a's ca.pem.
rotation_current_ca() {
    local role=$1 file
    file=$(rotation_private)/current-$role.pem
    if [ "$role" = node ]; then
        rotation_served_chain "$(api_node)" > "$file" || return 1
        rotation_checker fingerprint "$file" | sed -n 2p
    else
        rel exec --namespace soak-mtls soak-mtls-a -- cat /run/reliaburger/identity/ca.pem > "$file" 2> /dev/null \
            || return 1
        rotation_checker fingerprint "$file" | head -n 1
    fi
}

# Run relish on the council leader: a rotation runs only there.
rotation_on_leader() {
    local leader
    leader=$(current_leader) || leader=$(api_node)
    rel_on "$leader" "$@"
}

# Rotate ROLE's intermediate CA (node or workload) with the root backup.
rotation_ca() {
    local role=$1 index=$2 public paths backup identity old output status=0 now
    public=$(rotation_public)
    if [ "${down[1]}${down[2]}${down[3]}" != 000 ]; then
        rotation_note "ROTATE at=$(date +%s) role=$role result=skipped detail=cycle $index: a node is down"
        return 0
    fi
    paths=$(rotation_root_backup) || {
        rotation_note "ROTATE at=$(date +%s) role=$role result=failed detail=no root CA backup and identity found"
        return 1
    }
    backup=$(printf '%s\n' "$paths" | sed -n 1p)
    identity=$(printf '%s\n' "$paths" | sed -n 2p)
    # Without the CA it replaces, nothing could tell the new one from it:
    # try again next cycle.
    if ! old=$(rotation_current_ca "$role") || [ -z "$old" ]; then
        rotation_note "ROTATE at=$(date +%s) role=$role result=failed detail=could not read the current $role CA"
        return 1
    fi
    output=$(rotation_on_leader ca rotate --role "$role" --root-backup "$backup" --identity "$identity" 2>&1) \
        || status=$?
    now=$(date +%s)
    if [ "$status" -ne 0 ]; then
        rotation_note "ROTATE at=$now role=$role result=failed old=$old detail=$(rotation_one_line "$output")"
        event --phase "feature:rotation:rotate-$role" --verdict fail --detail "cycle $index: $(rotation_one_line "$output")"
        return 1
    fi
    echo "$now" > "$public/$role.rotated"
    rotation_note "ROTATE at=$now role=$role result=begun old=$old detail=$(rotation_one_line "$output")"
    feature_done rotation "rotate-$role" "cycle $index"
    [ "$role" != node ] || rotation_finalise node "$(feature_wait "$(rotation_wait)")"
}

# Try to finalise ROLE's rotation, for up to WAIT seconds. A refusal that
# says when the old CA's leaves run out waits until then if that's in time,
# and no attempt is made before it.
rotation_finalise() {
    local role=$1 wait=$2 public deadline output status until now next
    public=$(rotation_public)
    [ -f "$public/$role.rotated" ] && [ ! -f "$public/$role.finalised" ] || return 0
    deadline=$(( $(date +%s) + wait ))
    while :; do
        now=$(date +%s)
        until=$(cat "$public/$role.until" 2>/dev/null) || until=
        if [ -n "$until" ] && [ "$now" -lt "$until" ]; then
            [ "$until" -le "$deadline" ] || return 0
            sleep $(( until - now ))
            continue
        fi
        rotation_read_follows || return 0
        status=0
        output=$(rotation_on_leader ca rotate --role "$role" --finalize 2>&1) || status=$?
        now=$(date +%s)
        if [ "$status" -eq 0 ]; then
            echo "$now" > "$public/$role.finalised"
            rotation_note "FINALISE at=$now role=$role result=ok detail=$(rotation_one_line "$output")"
            feature_done rotation "finalise-$role" "$(( now - $(cat "$public/$role.rotated") )) s after the rotation"
            return 0
        fi
        rotation_note "FINALISE at=$now role=$role result=refused detail=$(rotation_one_line "$output")"
        until=$(rotation_checker until "$output") && echo $(( until + 5 )) > "$public/$role.until"
        next=$(( now + 10 ))
        [ "$next" -le "$deadline" ] || return 0
        sleep 10
    done
}

# Rotate the workload JWT signing key, keeping an API token from before it.
rotation_jwt() {
    local index=$1 public private node before output status=0 now fields
    public=$(rotation_public)
    private=$(rotation_private)
    node=$(api_node)
    # Any node's instance holds a token from before the rotation.
    if ! rotation_identity_anywhere "$node" soak-mtls-a > "$private/before.txt" 2> /dev/null \
        || ! rotation_checker old-token "$private/before.txt" "$private/old-token.header" > "$private/old-token.exp"; then
        rm -f "$private/old-token.header"
    fi
    api_get "$node" /v1/identity/jwks > "$private/jwks-before.json" 2>/dev/null || true
    before=$(rotation_checker kids "$private/jwks-before.json")
    output=$(rotation_on_leader --output json identity rotate-signing-key 2>&1) || status=$?
    now=$(date +%s)
    if [ "$status" -ne 0 ] || ! fields=$(rotation_checker jwt-rotated "$output"); then
        rotation_note "JWTROTATE at=$now result=failed before=${before:--} detail=$(rotation_one_line "$output")"
        event --phase feature:rotation:rotate-jwt --verdict fail --detail "cycle $index: $(rotation_one_line "$output")"
        return 1
    fi
    echo "$now" > "$public/jwt.rotated"
    printf '%s\n' "$fields" > "$public/jwt.fields"
    rotation_note "JWTROTATE at=$now result=ok before=${before:--} $fields"
    feature_done rotation rotate-jwt "cycle $index"
    # Each node picks the new key up within five seconds.
    sleep 10
    rotation_jwt_observe
}

# What an identity read prints: cert.pem, then ca.pem, then the tokens.
# shellcheck disable=SC2016  # the container's shell expands these
rotation_identity_script='cd /run/reliaburger/identity && cat cert.pem ca.pem && printf "token %s\n" "$(cat token)" && printf "api-token %s\n" "$(cat api-token)"'

# NODE's soak-mtls-a identity files, read through NODE's own API.
# soak-mtls-a runs on every node; `relish exec` would fall back to another
# node's instance when NODE's isn't running, and the note would name the
# wrong node (#2682).
rotation_identity_read() {
    node_exec "$1" soak-mtls-a soak-mtls "$rotation_identity_script"
}

# APP's identity files from whichever instance relish picks: NODE's when it
# runs one, otherwise another node's. For reads that needn't be NODE's own,
# such as soak-mtls-b, which runs on one node.
rotation_identity_anywhere() {
    rel_on "$1" exec --namespace soak-mtls "$2" -- sh -c "$rotation_identity_script"
}

# The JWT rotation's view from every node: its JWKS, and whether it still
# takes the token from before the rotation. Once the old key's window is
# over and every node has dropped it, the retirement is done.
rotation_jwt_observe() {
    local public private node now code exp retire_after old gone=0 up=0
    public=$(rotation_public)
    private=$(rotation_private)
    [ -f "$public/jwt.rotated" ] || return 0
    exp=$(cat "$private/old-token.exp" 2>/dev/null) || exp=0
    retire_after=$(sed -n 's/.*retire_after=\([0-9]*\).*/\1/p' "$public/jwt.fields")
    old=$(sed -n 's/.*retiring=\([^ ]*\).*/\1/p' "$public/jwt.fields")
    for node in 1 2 3; do
        [ "${down[node]}" = 0 ] || continue
        up=$(( up + 1 ))
        now=$(date +%s)
        if api_get "$node" /v1/identity/jwks > "$private/jwks-$node.json" 2>/dev/null; then
            rotation_note "$(rotation_checker jwks "${vm[node]}" "$private/jwks-$node.json" "$now")"
        fi
        [ -f "$private/old-token.header" ] || continue
        code=$(curl -sS -o /dev/null -w '%{http_code}' --max-time 20 --cacert "$ca" -H @"$private/old-token.header" \
            --connect-to "${vm[node]}:9117:127.0.0.1:$(( api_port + node - 1 ))" "https://${vm[node]}:9117/v1/resolve" \
            2>/dev/null) || true
        rotation_note "OLDTOKEN at=$now node=${vm[node]} exp=$exp status=${code:-000}"
        if [ "$now" -gt $(( retire_after + 60 )) ] && [ "$code" != 200 ] \
            && ! rotation_checker kids "$private/jwks-$node.json" | tr ',' '\n' | grep -qx "$old"; then
            gone=$(( gone + 1 ))
        fi
    done
    if [ "$up" -eq 3 ] && [ "$gone" -eq 3 ] && [ ! -f "$public/jwt.retired" ]; then
        date +%s > "$public/jwt.retired"
        feature_done rotation retire-jwt "$(( $(date +%s) - $(cat "$public/jwt.rotated") )) s after the rotation"
    fi
}

# Every node's served API certificate and the Node CA beside it.
rotation_served() {
    local node now status=0
    for node in 1 2 3; do
        [ "${down[node]}" = 0 ] || continue
        now=$(date +%s)
        rotation_served_chain "$node" > "$(rotation_private)/served-$node.txt" || status=1
        rotation_note "$(rotation_checker served "${vm[node]}" "$(rotation_private)/served-$node.txt" "$ca" "$now")"
    done
    return "$status"
}

# Each soak-mtls instance's certificate, bundle and tokens, against the
# JWKS of the node that served the read.
rotation_identities() {
    local node now file status=0 first=
    for node in 1 2 3; do
        [ "${down[node]}" = 0 ] || continue
        [ -n "$first" ] || first=$node
        file=$(rotation_private)/identity-$node.txt
        api_get "$node" /v1/identity/jwks > "$(rotation_private)/jwks-$node.json" 2>/dev/null || status=1
        rotation_identity_read "$node" > "$file" 2>/dev/null || { status=1; continue; }
        now=$(date +%s)
        rotation_note "$(rotation_checker identity "${vm[node]}" soak-mtls-a "$file" "$(rotation_private)/jwks-$node.json" "$now")"
    done
    [ -n "$first" ] || return "$status"
    file=$(rotation_private)/identity-b.txt
    rotation_identity_anywhere "$first" soak-mtls-b > "$file" 2>/dev/null || return 1
    now=$(date +%s)
    rotation_note "$(rotation_checker identity "${vm[first]}" soak-mtls-b "$file" "$(rotation_private)/jwks-$first.json" "$now")"
    return "$status"
}

# The rotations' audit records since the run started.
rotation_audit() {
    local since action status=0
    since=$(cat "$(rotation_public)/started")
    for action in 'ca.*' identity.signing_key_rotated identity.signing_key_retired; do
        rel --output json audit --cluster --since "$since" --action "$action" --limit 1000 \
            > "$(rotation_private)/audit.json" 2>/dev/null || { status=1; continue; }
        rotation_note "$(rotation_checker audit "$(rotation_private)/audit.json" "$(date +%s)")"
    done
    return "$status"
}

feature_rotation_cycle() {
    # Each relish call gets 90 s (rel_on reads rel_budget), not the
    # harness's 330: none of these should take long, and a slot mustn't
    # hang on one.
    # shellcheck disable=SC2034
    local index=$1 public status=0 rel_budget=90
    public=$(rotation_public)
    [ -d "$public" ] || feature_rotation_applied || return 1
    rotation_finalise node "$(feature_wait "$(rotation_wait)")" || status=1
    rotation_finalise workload "$(feature_wait "$(rotation_wait)")" || status=1
    if [ "$index" -ge "$(rotation_due jwt)" ] && [ ! -f "$public/jwt.rotated" ]; then
        rotation_jwt "$index" || status=1
    fi
    if [ "$index" -ge "$(rotation_due workload)" ] && [ ! -f "$public/workload.rotated" ]; then
        rotation_ca workload "$index" || status=1
    fi
    if [ "$index" -ge "$(rotation_due node)" ] && [ ! -f "$public/node.rotated" ]; then
        rotation_ca node "$index" || status=1
    fi
    if [ -f "$public/node.rotated" ] || [ -f "$public/workload.rotated" ] || [ -f "$public/jwt.rotated" ]; then
        rotation_audit || status=1
    fi
    return "$status"
}

feature_rotation_collect() {
    # shellcheck disable=SC2034  # rel_on reads rel_budget
    local kind=$2 public status=0 rel_budget=90
    [ "$kind" = heavy ] || return 0
    public=$(rotation_public)
    [ -d "$public" ] || return 0
    if [ -z "${window_label:-}" ]; then
        rotation_finalise node 0 || status=1
        rotation_finalise workload 0 || status=1
    fi
    [ ! -f "$public/node.rotated" ] || rotation_served || status=1
    rotation_identities || status=1
    rotation_jwt_observe || status=1
    return "$status"
}
