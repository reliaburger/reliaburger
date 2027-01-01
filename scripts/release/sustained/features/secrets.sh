# shellcheck shell=bash
# shellcheck disable=SC2154  # repository, schedule, ca, vm, down and api_port are the harness's
# The soak's secrets feature (the soak coverage plan's chunk C, #2646): its
# hooks, sourced by qualify-sustained.sh through sustained/feature-layer.sh.
# Sourcing this file defines functions and sets constants, nothing else.
# soak_features/secrets.py judges what these hooks collect.
#
# Two apps carry the secrets, and the harness writes their manifest itself,
# because their ciphertexts only exist once the cluster's keys do:
#
#   soak-secret     one instance per node, in `default`. SOAK_SECRET is
#                   ENC[AGE:...] sealed to `default`'s key, and SOAK_PROVIDED
#                   is PROVIDER[soak:value], which each node's provider
#                   answers from a root-only file the harness writes
#   soak-secret-ns  one instance, in the soak-secret namespace
#                   (secrets.toml); SOAK_SECRET is sealed to its key
#
# Every namespace has its own key (#3409). Up to 0.4.3 `default` shared the
# cluster's key, which is why these hooks, the checker's items and the
# record's rows call `default`'s key the `cluster` scope. The names stay so
# that records compare across releases; `relish secret pubkey` and `rotate`
# with no --namespace now mean `default`.
#
# Every value is 24 random bytes in hex, made by the harness. The plaintexts
# live in the isolated home ($home/soak-secrets, mode 0700), never in the
# evidence; the evidence keeps the ciphertexts and the SHA-256 digests
# (secrets/expected.json). Each instance's read hashes its own environment
# (/proc/1/environ), so only digests cross the API.
#
# At each heavy check the hooks read every instance; at the end of each cycle
# they give all three values new plaintexts and roll the apps, and the new
# digests must reach every instance within secrets_update_bound seconds. Once
# a tier they rotate `default`'s key and the namespace's key, finalise too
# early (refused, naming the app), re-encrypt, roll, finalise and roll again;
# and once a tier they check that a value sealed for one namespace doesn't
# decrypt in another and that the API refuses an exec without the right
# scope. At the end they look for every plaintext ever used in the evidence
# directory and in each node's Bun journal.
#
# Every check is on probation in 0.4.0's gate, so a failed setup doesn't
# stop the soak: it's recorded, and the rows fail.

secrets_image=public.ecr.aws/docker/library/busybox@sha256:9532d8c39891ca2ecde4d30d7710e01fb739c87a8b9299685c63704296b16028
secrets_guest=/var/lib/reliaburger/soak-secret
secrets_namespace=soak-secret
# soak_features/secrets.py has the same bound (UPDATE_BOUND).
secrets_update_bound=300
secrets_problem=

# What each instance runs: it notes a start token and sleeps.
secrets_command='["/bin/sh", "-c", "cat /proc/sys/kernel/random/uuid > /tmp/soak-start; trap '"'"'exit 0'"'"' TERM; while true; do sleep 3600 & wait $!; done"]'

# The read: the digest of each value as the instance's first process got it,
# never the value. boot_id is the node's, so a power-off shows as a new boot.
# shellcheck disable=SC2016  # expands in the instance
secrets_read_script='env=$(tr "\000" "\n" < /proc/1/environ)
value() { printf "%s\n" "$env" | sed -n "s/^$1=//p" | head -n 1; }
digest() { value "$1" | tr -d "\n" | sha256sum | cut -d " " -f 1; }
echo "boot $(cat /proc/sys/kernel/random/boot_id)"
echo "start $(cat /tmp/soak-start 2>/dev/null)"
echo "generation $(value SOAK_SECRET_GENERATION)"
echo "enc $(digest SOAK_SECRET)"
echo "provider $(digest SOAK_PROVIDED)"'

secrets_private() { printf '%s/soak-secrets' "$home"; }
secrets_public() { printf '%s/secrets' "$evidence"; }
secrets_checker() { python3 "$repository/scripts/release/soak_features/secrets.py" "$@"; }

# The cycle that rotates the keys and the one that checks isolation: early,
# so a fast tier reaches both, and before a final's all-off at hour 6.
secrets_rotation_cycle() { if [ "$schedule" = compressed ]; then echo 1; else echo 3; fi; }
secrets_isolation_cycle() { if [ "$schedule" = compressed ]; then echo 0; else echo 2; fi; }

# A new plaintext for NAME (enc, provider or namespace). Every value ever
# used goes into `values`, which the final scan looks for.
secrets_new_value() {
    local private value
    private=$(secrets_private)
    value=$(openssl rand -hex 24) || return 1
    (umask 077 && printf '%s' "$value" > "$private/$1.new" && mv "$private/$1.new" "$private/$1" \
        && printf '%s\n' "$value" >> "$private/values")
}

# Keep every current plaintext and ciphertext as the previous one, so an
# update that goes wrong part of the way can put them all back.
secrets_keep_previous() {
    local private public name
    private=$(secrets_private)
    public=$(secrets_public)
    for name in enc provider namespace; do
        cp -p "$private/$name" "$private/$name.previous" || return 1
        [ ! -f "$public/$name.enc" ] || cp -p "$public/$name.enc" "$public/$name.enc.previous" || return 1
    done
}

# Put the previous plaintexts and ciphertexts back.
secrets_restore() {
    local private public name
    private=$(secrets_private)
    public=$(secrets_public)
    for name in enc provider namespace; do
        [ ! -f "$private/$name.previous" ] || cp -p "$private/$name.previous" "$private/$name"
        [ ! -f "$public/$name.enc.previous" ] || cp -p "$public/$name.enc.previous" "$public/$name.enc"
    done
}

secrets_digest() { sha256 "$(secrets_private)/$1"; }

secrets_init() {
    local private public name
    [ -n "${home:-}" ] && [ -n "${evidence:-}" ] || return 1
    private=$(secrets_private)
    public=$(secrets_public)
    (umask 077 && mkdir -p "$private") && chmod 700 "$private" && mkdir -p "$public" || return 1
    for name in enc provider namespace; do
        [ -s "$private/$name" ] || secrets_new_value "$name" || return 1
    done
    [ -s "$public/generation" ] || echo 0 > "$public/generation"
}

secrets_generation() { cat "$(secrets_public)/generation"; }
secrets_next_generation() { echo $(( $(secrets_generation) + 1 )) > "$(secrets_public)/generation"; }

# Run relish on the council leader. A follower answers `relish secret rotate`
# with "not the leader" rather than passing it on (6 December's fast tier:
# both rotations failed after a leader kill had moved the leader off node 1).
secrets_on_leader() {
    local leader
    leader=$(current_leader) || leader=$(api_node)
    rel_on "$leader" "$@"
}

# SCOPE's public key: cluster (`default`'s), or the soak-secret namespace's.
secrets_pubkey() {
    if [ "$1" = cluster ]; then rel secret pubkey; else rel secret pubkey --namespace "$secrets_namespace"; fi
}

# Seal NAME's plaintext to SCOPE's current key, into NAME.enc in the evidence.
secrets_encrypt() {
    local name=$1 scope=$2 public pubkey
    public=$(secrets_public)
    pubkey=$(secrets_pubkey "$scope" 2>> "$public/encrypt.log") && [ -n "$pubkey" ] || return 1
    rel secret encrypt --pubkey "$pubkey" --value-file "$(secrets_private)/$name" > "$public/$name.enc.new" 2>> "$public/encrypt.log" \
        && grep -q '^ENC\[AGE:' "$public/$name.enc.new" && mv "$public/$name.enc.new" "$public/$name.enc"
}

# The digests every read must show, at the current generation; `previous`
# also accepts the values before the last update (an update that didn't
# reach every instance).
secrets_write_expected() {
    local private name digests=()
    private=$(secrets_private)
    for name in enc provider namespace; do
        digests+=("$name=$(secrets_digest "$name")")
        if [ "${1:-}" = previous ] && [ -f "$private/$name.previous" ]; then
            digests+=("$name=$(sha256 "$private/$name.previous")")
        fi
    done
    python3 - "$(secrets_public)/expected.json" "$(secrets_generation)" "${digests[@]}" <<'PY'
import json, os, sys
path, generation = sys.argv[1], int(sys.argv[2])
expected = {"generation": generation, "enc": [], "provider": [], "namespace": []}
for item in sys.argv[3:]:
    name, digest = item.split("=", 1)
    if digest not in expected[name]:
        expected[name].append(digest)
with open(path + ".new", "w") as file:
    json.dump(expected, file, indent=1, sort_keys=True)
os.replace(path + ".new", path)
PY
}

# The two apps at the current generation and ciphertexts.
secrets_write_manifest() {
    local public generation
    public=$(secrets_public)
    generation=$(secrets_generation)
    cat > "$public/workloads.toml" <<TOML
# The soak's secrets apps (sustained/features/secrets.sh), generation $generation.
[app.soak-secret]
image = "$secrets_image"
command = $secrets_command
replicas = "*"
memory = "4Mi-32Mi"

[app.soak-secret.env]
SOAK_SECRET_GENERATION = "$generation"
SOAK_SECRET = "$(cat "$public/enc.enc")"
SOAK_PROVIDED = "PROVIDER[soak:value]"

[app.soak-secret-ns]
namespace = "$secrets_namespace"
image = "$secrets_image"
command = $secrets_command
memory = "4Mi-32Mi"

[app.soak-secret-ns.env]
SOAK_SECRET_GENERATION = "$generation"
SOAK_SECRET = "$(cat "$public/namespace.enc")"
TOML
}

secrets_apply() {
    local public
    public=$(secrets_public)
    secrets_write_manifest && rel apply -f "$public/workloads.toml" > "$public/apply-$(secrets_generation).log" 2>&1
}

# The guest script that writes the provider's value, read from stdin so the
# value never shows in a process list.
secrets_value_script() {
    printf 'set -e\numask 077\nmkdir -p %s\nchmod 700 %s\ncat > %s/value.new <<"VALUE"\n%s\nVALUE\nmv %s/value.new %s/value\n' \
        "$secrets_guest" "$secrets_guest" "$secrets_guest" "$(cat "$(secrets_private)/provider")" "$secrets_guest" "$secrets_guest"
}

# The guest script that installs the provider: one JSON request in, the
# value beside it out (the protocol in manual 10, "Secrets from a provider").
secrets_provider_script() {
    cat <<GUEST
set -e
umask 077
mkdir -p $secrets_guest
chmod 700 $secrets_guest
cat > $secrets_guest/provider.new <<'PROVIDER'
#!/bin/sh
# The soak's secret provider (scripts/release/sustained/features/secrets.sh).
IFS= read -r request || [ -n "\$request" ] || exit 1
case \$request in
    *'"path":"value"'*|*'"path": "value"'*) ;;
    *) printf '{"version":1,"error":"the soak provider only knows the path value"}\\n'; exit 0 ;;
esac
value=\$(tr -d '\\n' < $secrets_guest/value) || exit 1
[ -n "\$value" ] || exit 1
printf '{"version":1,"value":"%s"}\\n' "\$value"
PROVIDER
chmod 700 $secrets_guest/provider.new
mv $secrets_guest/provider.new $secrets_guest/provider
GUEST
}

# Write the provider's current value on every node; on a failure, put the
# previous one back everywhere.
secrets_push_provider() {
    local node back public
    public=$(secrets_public)
    for node in 1 2 3; do
        if ! secrets_value_script | gsh_in "$node" >> "$public/provider.log" 2>&1; then
            cp -p "$(secrets_private)/provider.previous" "$(secrets_private)/provider"
            for back in 1 2 3; do secrets_value_script | gsh_in "$back" >> "$public/provider.log" 2>&1 || true; done
            return 1
        fi
    done
}

# The JSON body of an exec that runs the read.
secrets_read_request() {
    python3 -c 'import json, sys; print(json.dumps({"command": ["/bin/sh", "-c", sys.argv[1]]}))' "$secrets_read_script"
}

# Run the read in APP's instance on NODE, through that node's own API (it
# runs only its own instances; `relish exec` falls back to another node's
# instance when NODE's isn't running, #2682). Prints the agent's JSON answer.
secrets_exec() {
    local node=$1 app=$2 namespace=$3
    secrets_read_request | curl -fsS --max-time 60 --cacert "$ca" -H @"$evidence/.auth-header" \
        -H 'Content-Type: application/json' --data-binary @- \
        --connect-to "${vm[node]}:9117:127.0.0.1:$(( api_port + node - 1 ))" \
        "https://${vm[node]}:9117/v1/exec/$app/$namespace"
}

# The HTTP status of the same exec with the token in HEADER_FILE.
secrets_exec_status() {
    local node=$1 app=$2 namespace=$3 header=$4
    secrets_read_request | curl -sS -o /dev/null -w '%{http_code}' --max-time 60 --cacert "$ca" -H @"$header" \
        -H 'Content-Type: application/json' --data-binary @- \
        --connect-to "${vm[node]}:9117:127.0.0.1:$(( api_port + node - 1 ))" \
        "https://${vm[node]}:9117/v1/exec/$app/$namespace"
}

# The node (1-3) running APP, or nothing.
secrets_node_of() {
    local name
    name=$(instances_json 2>/dev/null | python3 -c '
import json, sys
for instance in json.load(sys.stdin):
    if instance.get("app_name") == sys.argv[1] and instance.get("state") == "ready":
        print(instance.get("node", "")); break' "$1" 2>/dev/null) || return 0
    [ -z "$name" ] || node_index "$name" || true
}

# One read of every instance into DIRECTORY: secrets-node-VM.json (or .err)
# for each node, secrets-namespace.json (or .err), and the digests expected.
secrets_read_all() {
    local directory=$1 node name ns_node
    for node in 1 2 3; do
        name=$directory/secrets-node-${vm[node]}
        if [ "${down[node]}" = 1 ]; then echo down > "$name.err"; continue; fi
        if secrets_exec "$node" soak-secret default > "$name.json" 2> "$name.err"; then rm -f "$name.err"; else rm -f "$name.json"; fi
    done
    name=$directory/secrets-namespace
    ns_node=$(secrets_node_of soak-secret-ns)
    if [ -z "$ns_node" ]; then
        echo "no running instance of $secrets_namespace/soak-secret-ns" > "$name.err"
    elif secrets_exec "$ns_node" soak-secret-ns "$secrets_namespace" > "$name.json" 2> "$name.err"; then
        rm -f "$name.err"
    else
        rm -f "$name.json"
    fi
    cp "$(secrets_public)/expected.json" "$directory/secrets-expected.json" 2>/dev/null || true
}

# Wait up to SECONDS for every instance to show the expected values at the
# current generation; secrets_problem says why they never did.
secrets_wait() {
    local started deadline directory
    started=$(date +%s)
    deadline=$(( started + $1 ))
    directory=$(secrets_public)/wait
    while :; do
        rm -rf "${directory:?}"
        mkdir -p "$directory"
        secrets_read_all "$directory"
        if secrets_problem=$(secrets_checker verify "$directory"); then return 0; fi
        [ "$(date +%s)" -lt "$deadline" ] || return 1
        sleep 5
    done
}

# The namespace's key arrives with its apply; this waits for a node that
# has not applied it yet.
secrets_wait_namespace_key() {
    local deadline=$(( $(date +%s) + $1 ))
    until secrets_pubkey namespace > /dev/null 2>&1; do
        [ "$(date +%s)" -lt "$deadline" ] || return 1
        sleep 5
    done
}

# Seal the values the first time, deploy the apps and wait for them.
secrets_setup() {
    local public
    secrets_init || { secrets_problem='could not make the secret values'; return 1; }
    public=$(secrets_public)
    secrets_wait_namespace_key 120 \
        || { secrets_problem="namespace $secrets_namespace has no key of its own 120 s after its apply"; return 1; }
    [ -s "$public/enc.enc" ] || secrets_encrypt enc cluster \
        || { secrets_problem="could not seal a value to default's key (secrets/encrypt.log)"; return 1; }
    [ -s "$public/namespace.enc" ] || secrets_encrypt namespace namespace \
        || { secrets_problem="could not seal a value to namespace $secrets_namespace's key (secrets/encrypt.log)"; return 1; }
    secrets_write_expected
    secrets_apply || { secrets_problem="applying the secrets apps failed (secrets/apply-$(secrets_generation).log)"; return 1; }
    secrets_wait "$secrets_update_bound" || { secrets_problem="not every instance shows its secrets: $secrets_problem"; return 1; }
}

feature_secrets_configure() {
    local node=$1 public
    secrets_init || return 1
    public=$(secrets_public)
    { secrets_provider_script; secrets_value_script; } | gsh_in "$node" >> "$public/provider.log" 2>&1 || return 1
    settings+=("secret_providers.soak.binary=\"$secrets_guest/provider\"" 'secret_providers.soak.timeout_secs=5')
    if [ ! -f "$public/configured" ]; then
        meta deviations+ "node.toml \`[secret_providers.soak]\` runs $secrets_guest/provider, a shell script the harness installs, which answers \`PROVIDER[soak:value]\` from a root-only file beside it (the secrets feature, soak_features/secrets.py)"
        touch "$public/configured"
    fi
}

feature_secrets_applied() {
    secrets_problem=
    if secrets_setup; then
        event --phase feature:secrets:setup --verdict ok --detail "generation $(secrets_generation)"
        return 0
    fi
    # On probation, a secrets setup that fails is the feature's failure, not the soak's.
    event --phase feature:secrets:setup --verdict fail --detail "$secrets_problem"
    meta notes+ "Soak feature secrets: the setup failed ($secrets_problem); the feature's rows fail"
    return 0
}

# Give every value a new plaintext, roll the apps and time how long the new
# digests take to reach every instance.
secrets_update() {
    local index=$1 node started bound
    for node in 1 2 3; do
        if [ "${down[node]}" = 1 ]; then
            event --phase feature:secrets:update --verdict skipped --detail "cycle $index: ${vm[node]} is down"
            return 0
        fi
    done
    if ! { secrets_keep_previous && secrets_new_value enc && secrets_new_value provider && secrets_new_value namespace \
        && secrets_encrypt enc cluster && secrets_encrypt namespace namespace; }; then
        secrets_restore
        secrets_problem='could not make and seal new values'
        secrets_update_failed "$index"
        return 1
    fi
    secrets_push_provider \
        || { secrets_restore; secrets_problem='could not write the new provider value on every node'; secrets_update_failed "$index"; return 1; }
    secrets_next_generation
    secrets_write_expected
    started=$(date +%s)
    if ! secrets_apply; then
        secrets_write_expected previous
        secrets_problem='applying the secrets apps failed'
        secrets_update_failed "$index"
        return 1
    fi
    bound=$(feature_wait "$secrets_update_bound")
    if ! secrets_wait "$bound"; then
        secrets_write_expected previous
        if [ "$bound" -lt "$secrets_update_bound" ]; then
            # Not a missed bound: the slot ran out of time first.
            secrets_problem="gave up after $bound s, when the slot ran out of time: $secrets_problem"
            meta secrets_updates+ "{\"cycle\": $index, \"ok\": false, \"gave_up\": true}"
            event --phase feature:secrets:update --verdict gave-up --detail "cycle $index: $secrets_problem"
            return 1
        fi
        secrets_update_failed "$index"
        return 1
    fi
    meta secrets_updates+ "{\"cycle\": $index, \"ok\": true, \"seconds\": $(( $(date +%s) - started ))}"
    feature_done secrets update "cycle $index: every instance had the new values $(( $(date +%s) - started )) s after the apply"
}

secrets_update_failed() {
    meta secrets_updates+ "{\"cycle\": $1, \"ok\": false}"
    event --phase feature:secrets:update --verdict fail --detail "cycle $1: $secrets_problem"
}

# The step results of a rotation, one file each in secrets/rotation/.
secrets_step() { echo "$3" > "$(secrets_public)/rotation/$1-$2"; }

# Rotate `default`'s key and the namespace's, both at once, so the soak pays
# for two rolls rather than four.
secrets_rotate() {
    local index=$1 public log scope step old new output offender started finalised status=0
    public=$(secrets_public)
    log=$public/rotation.log
    mkdir -p "$public/rotation"
    started=$(date +%s)
    for scope in cluster namespace; do
        for step in rotated early_finalise_refused intact_after_reencrypt finalised intact_after_finalise; do
            secrets_step "$scope" "$step" false
        done
    done
    for scope in cluster namespace; do
        old=$(secrets_pubkey "$scope" 2>> "$log") || old=
        if [ "$scope" = cluster ]; then secrets_on_leader secret rotate >> "$log" 2>&1; else secrets_on_leader secret rotate --namespace "$secrets_namespace" >> "$log" 2>&1; fi \
            && new=$(secrets_pubkey "$scope" 2>> "$log") && [ -n "$new" ] && [ "$new" != "$old" ] \
            && secrets_step "$scope" rotated true
    done
    # Too early: the apps' values still need the old keys, and the refusal names them.
    for scope in cluster namespace; do
        if [ "$scope" = cluster ]; then
            offender=default/soak-secret/
            output=$(secrets_on_leader secret rotate --finalize 2>&1) && { echo "$output" >> "$log"; continue; }
        else
            offender=$secrets_namespace/soak-secret-ns/
            output=$(secrets_on_leader secret rotate --finalize --namespace "$secrets_namespace" 2>&1) && { echo "$output" >> "$log"; continue; }
        fi
        echo "$output" >> "$log"
        case $output in *"$offender"*) secrets_step "$scope" early_finalise_refused true ;; esac
    done
    # The same plaintexts, sealed to the new keys.
    if secrets_encrypt enc cluster && secrets_encrypt namespace namespace; then
        secrets_next_generation
        secrets_write_expected
        if secrets_apply && secrets_wait "$(feature_wait "$secrets_update_bound")"; then
            secrets_step cluster intact_after_reencrypt true
            secrets_step namespace intact_after_reencrypt true
        fi
    fi
    finalised=false
    for scope in cluster namespace; do
        if [ "$scope" = cluster ]; then secrets_on_leader secret rotate --finalize >> "$log" 2>&1; else secrets_on_leader secret rotate --finalize --namespace "$secrets_namespace" >> "$log" 2>&1; fi \
            && secrets_step "$scope" finalised true && finalised=true
    done
    # Every instance starts again with only the new keys left.
    if [ "$finalised" = true ]; then
        secrets_next_generation
        secrets_write_expected
        if secrets_apply && secrets_wait "$(feature_wait "$secrets_update_bound")"; then
            for scope in cluster namespace; do
                [ "$(cat "$public/rotation/$scope-finalised")" != true ] || secrets_step "$scope" intact_after_finalise true
            done
        fi
    fi
    meta secrets_rotation "json:$(python3 - "$public/rotation" "$index" "$(( $(date +%s) - started ))" <<'PY'
import json, sys
from pathlib import Path
result = {"cycle": int(sys.argv[2]), "seconds": int(sys.argv[3])}
for path in sorted(Path(sys.argv[1]).iterdir()):
    scope, _, step = path.name.partition("-")
    result.setdefault(scope, {})[step] = path.read_text().strip() == "true"
print(json.dumps(result, sort_keys=True))
PY
)"
    for scope in cluster namespace; do
        if grep -q false "$public/rotation/$scope"-*; then
            event --phase "feature:secrets:rotate-$scope" --verdict fail \
                --detail "cycle $index: $(grep -l false "$public/rotation/$scope"-* | sed 's|.*/||' | tr '\n' ' ')"
            status=1
        else
            feature_done secrets "rotate-$scope" "cycle $index"
        fi
    done
    return "$status"
}

# A value sealed for one namespace must not decrypt in another, and the API
# must refuse an exec to a token without the right role or namespace.
secrets_isolation() {
    local public private deadline listing node status checks=() result
    public=$(secrets_public)
    private=$(secrets_private)
    cat > "$public/thieves.toml" <<TOML
# Values sealed for the other namespace (sustained/features/secrets.sh): neither may start.
[app.soak-secret-thief]
image = "$secrets_image"
command = $secrets_command
memory = "4Mi-32Mi"
env = { SOAK_SECRET = "$(cat "$public/namespace.enc")" }

[app.soak-secret-thief-ns]
namespace = "$secrets_namespace"
image = "$secrets_image"
command = $secrets_command
memory = "4Mi-32Mi"
env = { SOAK_SECRET = "$(cat "$public/enc.enc")" }
TOML
    local default_refused=inconclusive namespace_refused=inconclusive started_any=false
    if rel apply -f "$public/thieves.toml" > "$public/thieves-apply.log" 2>&1; then
        deadline=$(( $(date +%s) + $(feature_wait 120) ))
        # Always look at least once: under load the apply can use up the
        # slot, and a thief already refused for its secret is an answer.
        while :; do
            listing=$public/thieves-apps.json
            if ! rel --output json apps > "$listing" 2>/dev/null; then
                [ "$(date +%s)" -lt "$deadline" ] || break
                sleep 5; continue
            fi
            result=$(python3 - "$listing" "$secrets_namespace" <<'PY'
import json, re, sys
rows = {(row.get("namespace"), row.get("app")): row for row in json.load(open(sys.argv[1]))}
words = []
for key in (("default", "soak-secret-thief"), (sys.argv[2], "soak-secret-thief-ns")):
    row = rows.get(key) or {}
    if row.get("running", 0) > 0:
        words.append("running")
    elif re.search(r"secret|decrypt", row.get("reason") or "", re.I):
        words.append("refused")
    else:
        words.append("waiting")
print(" ".join(words))
PY
) || result='waiting waiting'
            # A thief that runs has decrypted what it shouldn't have: no need to wait on.
            case $result in *running*) started_any=true; break ;; esac
            [ "${result% *}" != refused ] || default_refused=true
            [ "${result#* }" != refused ] || namespace_refused=true
            if [ "$default_refused" = true ] && [ "$namespace_refused" = true ]; then break; fi
            [ "$(date +%s)" -lt "$deadline" ] || break
            sleep 5
        done
    fi
    # A thief that never ran and was never refused for its secret (refused
    # for room, say, on 6 December) proves nothing either way: inconclusive.
    if [ "$started_any" = true ]; then default_refused=false; namespace_refused=false; fi
    rel delete soak-secret-thief >> "$public/thieves-apply.log" 2>&1 || true
    rel delete soak-secret-thief-ns --namespace "$secrets_namespace" >> "$public/thieves-apply.log" 2>&1 || true
    checks+=("a value sealed to $secrets_namespace's key does not decrypt in default=$default_refused")
    checks+=("a value sealed to the cluster key does not decrypt in $secrets_namespace=$namespace_refused")

    # Two short-lived tokens: one read-only, one a deployer for default only.
    # Their secrets stay in the isolated home, beside the plaintexts.
    # Refused (401, 403) is true and answered (200) false; anything else, a
    # 404 from a node with no instance say, is inconclusive.
    local reader=inconclusive other=inconclusive control=false token
    rel_on 1 token revoke soak-secret-reader > /dev/null 2>&1 || true
    rel_on 1 token revoke soak-secret-other > /dev/null 2>&1 || true
    if token=$(rel_on 1 token create --name soak-secret-reader --role read-only --ttl-days 1 2>> "$public/tokens.log") \
        && (umask 077 && printf 'Authorization: Bearer %s\n' "$token" > "$private/reader.header") \
        && token=$(rel_on 1 token create --name soak-secret-other --role deployer --namespaces default --ttl-days 1 2>> "$public/tokens.log") \
        && (umask 077 && printf 'Authorization: Bearer %s\n' "$token" > "$private/other.header"); then
        # A new token reaches the other nodes within about five seconds.
        sleep 6
        status=$(secrets_exec_status 1 soak-secret default "$private/reader.header" 2>> "$public/tokens.log") || true
        echo "read-only token, exec soak-secret: $status" >> "$public/tokens.log"
        case $status in 401|403) reader=true ;; 200) reader=false ;; esac
        status=$(secrets_exec_status 1 soak-secret default "$private/other.header" 2>> "$public/tokens.log") || true
        echo "default deployer token, exec default/soak-secret: $status" >> "$public/tokens.log"
        [ "$status" != 200 ] || control=true
        node=$(secrets_node_of soak-secret-ns)
        if [ -n "$node" ] && [ "$control" = true ]; then
            status=$(secrets_exec_status "$node" soak-secret-ns "$secrets_namespace" "$private/other.header" 2>> "$public/tokens.log") || true
            echo "default deployer token, exec $secrets_namespace/soak-secret-ns: $status" >> "$public/tokens.log"
            case $status in 401|403) other=true ;; 200) other=false ;; esac
        fi
    fi
    rel_on 1 token revoke soak-secret-reader >> "$public/tokens.log" 2>&1 || true
    rel_on 1 token revoke soak-secret-other >> "$public/tokens.log" 2>&1 || true
    rm -f "$private/reader.header" "$private/other.header"
    checks+=("a read-only token cannot exec=$reader")
    checks+=("a deployer token for default cannot exec in $secrets_namespace=$other")

    meta secrets_isolation "json:$(python3 -c '
import json, sys
values = {"true": True, "false": False}
print(json.dumps({"checks": {item.rsplit("=", 1)[0]: values.get(item.rsplit("=", 1)[1], item.rsplit("=", 1)[1])
                             for item in sys.argv[1:]}}, sort_keys=True))' "${checks[@]}")"
    case "${checks[*]}" in
        *=false*) event --phase feature:secrets:isolation --verdict fail --detail "$(printf '%s; ' "${checks[@]}")"; return 1 ;;
        *=inconclusive*)
            # Try again at the next cycle's slot.
            rm -f "$public/isolation.done"
            event --phase feature:secrets:isolation --verdict inconclusive \
                --detail "$(printf '%s; ' "${checks[@]}")see secrets/thieves-apps.json for why"
            return 0 ;;
    esac
    feature_done secrets isolation 'both namespaces refused the other one'"'"'s value; both tokens were refused'
}

# Dropped at setup (feature-layer.sh): both apps go. The cycle's thieves
# and tokens never existed, since no cycle ran.
feature_secrets_teardown() {
    feature_delete secrets soak-secret "$secrets_namespace/soak-secret-ns"
}

feature_secrets_cycle() {
    local index=$1 status=0 public
    public=$(secrets_public)
    if [ ! -f "$public/expected.json" ]; then
        # The setup failed; try it again rather than run the cycle's checks blind.
        secrets_setup || { event --phase feature:secrets:setup --verdict fail --detail "cycle $index: $secrets_problem"; return 1; }
    fi
    if [ "$index" -ge "$(secrets_rotation_cycle)" ] && [ ! -f "$public/rotation.done" ]; then
        touch "$public/rotation.done"
        secrets_rotate "$index" || status=1
    else
        secrets_update "$index" || status=1
    fi
    if [ "$index" -ge "$(secrets_isolation_cycle)" ] && [ ! -f "$public/isolation.done" ]; then
        touch "$public/isolation.done"
        secrets_isolation || status=1
    fi
    return "$status"
}

# One roll a cycle, two more on the rotation's; the isolation probe adds its
# two minutes on its cycle (and on each one after it until it's conclusive).
feature_secrets_budget() {
    local budget=$(( secrets_update_bound + 60 ))
    [ "$1" -ne "$(secrets_rotation_cycle)" ] || budget=$(( 2 * secrets_update_bound + 60 ))
    [ "$1" -lt "$(secrets_isolation_cycle)" ] || [ -f "$(secrets_public)/isolation.done" ] || budget=$(( budget + 150 ))
    echo "$budget"
}

feature_secrets_plan() {
    if [ "$1" -eq "$(secrets_rotation_cycle)" ]; then
        echo feature:secrets:rotate-cluster feature:secrets:rotate-namespace
    else
        echo feature:secrets:update
    fi
    [ "$1" -ne "$(secrets_isolation_cycle)" ] || echo feature:secrets:isolation
}

feature_secrets_collect() {
    [ "$2" = heavy ] || return 0
    [ -d "$(secrets_public)" ] || return 0
    secrets_read_all "$1"
}

# The guest's half of the leak scan: how many lines of Bun's journal hold a
# value. The values arrive on stdin and stay in a root-only file under /run.
secrets_guest_scan() {
    # shellcheck disable=SC2016  # expands in the guest
    printf 'umask 077\nf=$(mktemp /run/soak-secret-values.XXXXXX)\ncat > "$f" <<"VALUES"\n%s\nVALUES\n' "$(cat "$(secrets_private)/values")"
    # shellcheck disable=SC2016
    printf '%s\n' 'echo "journal $(journalctl -u reliaburger --no-pager -q 2>/dev/null | grep -c -F -f "$f")"' 'rm -f "$f"'
}

# Read the apps back through the API as an admin, then look for every
# plaintext ever used in the evidence and in each node's journal.
feature_secrets_finish() {
    local public private final node
    public=$(secrets_public)
    private=$(secrets_private)
    [ -d "$public" ] && [ -s "$private/values" ] || return 0
    final=$public/final
    mkdir -p "$final"
    rel --output json apps > "$final/apps.json" 2>&1 || true
    rel --output json apps soak-secret > "$final/apps-soak-secret.json" 2>&1 || true
    rel --output json apps --namespace "$secrets_namespace" > "$final/apps-$secrets_namespace.json" 2>&1 || true
    rel --output json inspect soak-secret > "$final/inspect-soak-secret.json" 2>&1 || true
    rel --output json events > "$final/events.json" 2>&1 || true
    rel logs soak-secret --tail 200 > "$final/logs-soak-secret.txt" 2>&1 || true
    for node in 1 2 3; do
        [ "${down[node]}" = 0 ] || continue
        secrets_guest_scan | gsh_in "$node" > "$final/guest-${vm[node]}.txt" 2>&1 || true
    done
    secrets_checker scan "$evidence" "$private/values" > "$final/scan.json" || return 1
    meta secrets_leak_scan "json:$(python3 - "$final" <<'PY'
import json, re, sys
from pathlib import Path
final = Path(sys.argv[1])
result = json.loads((final / "scan.json").read_text())
result["guest"] = {}
for path in sorted(final.glob("guest-*.txt")):
    match = re.search(r"^journal (\d+)$", path.read_text(), re.M)
    result["guest"][path.stem[len("guest-"):]] = {"journal": int(match.group(1)) if match else "unread"}
print(json.dumps(result, sort_keys=True))
PY
)"
}
