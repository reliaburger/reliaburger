# shellcheck shell=bash
# shellcheck disable=SC2154  # evidence, repository, relish, vm, down and the helpers are qualify-sustained.sh's
# The recovery rehearsal lane's hooks (#632, the 0.4.2 plan's "Rehearsal"
# lane; soak_features/rehearsal.py says what the checker proves). Sourcing
# this file defines functions and does nothing else.
#
# A rehearsal restores an archive onto whichever node takes the copy, and
# relish lists the store from the Mac, so the store must be one every node
# and the Mac reach: the s3 feature's SeaweedFS on the Mac, in a bucket of
# its own, soak-volumes. Each node's Bun gets the server's address and keys
# from a systemd drop-in; node 1 (Btrfs, sustained/node-loss.sh, and the node
# label soak-vault) uploads its snapshots there, where the other nodes keep
# the soak's own directory, so the core's archive checks on them don't move.
#
# Once the cluster runs the lane applies soak-vault (a sequence file on a
# managed volume, pinned to node 1) from its own manifest. Every fourth
# cycle from cycle 2 the slot reads production (soak-vault's instance and
# line count), runs `relish snapshot rehearse soak-vault --from
# s3://soak-volumes/volumes --validate ...` from the Mac, reads production
# again, and appends one JSON line to $evidence/rehearsal/runs.jsonl.

# shellcheck source=../node-loss.sh
. "$repository/scripts/release/sustained/node-loss.sh"

REHEARSAL_BUCKET=soak-volumes
REHEARSAL_STORE=s3://soak-volumes/volumes
REHEARSAL_DROPIN=/etc/systemd/system/reliaburger.service.d/soak-rehearsal.conf
rehearsal_timeout=420

# The validation the copy must pass: the sequence file whole, 1..N.
# (An `exit` in a rule still runs END, so END must keep the verdict.)
rehearsal_validate=(sh -c 'awk '"'"'$1 != NR { bad = 1; exit } END { exit bad || NR == 0 }'"'"' /data/seq')

rehearsal_manifest() {
    cat <<'TOML'
[app.soak-vault]
image = "public.ecr.aws/docker/library/busybox@sha256:9532d8c39891ca2ecde4d30d7710e01fb739c87a8b9299685c63704296b16028"
memory = "1Mi-16Mi"
command = ["/bin/sh", "-c", '''
trap 'exit 0' TERM
f=/data/seq
touch "$f"
awk '$1 == NR' "$f" > "$f.tmp" && mv "$f.tmp" "$f" && sync
n=$(wc -l < "$f")
echo "RESUME $n"
while true; do
  n=$((n + 1))
  echo "$n" >> "$f"
  sync
  sleep 1
done
''']

[[app.soak-vault.volumes]]
path = "/data"
size = "64Mi"

[app.soak-vault.placement]
required = ["soak-vault=yes"]
TOML
}

# rehearsal_store_env COMMAND...: COMMAND with the server's address and keys
# for relish on the Mac, and none of the caller's own AWS settings.
rehearsal_store_env() {
    local credentials port name
    credentials=$(s3_credentials) || return 1
    port=$(s3_port) || return 1
    (
        for name in $(compgen -e); do
            case $name in AWS_*) unset "$name" ;; esac
        done
        export AWS_ENDPOINT=http://127.0.0.1:$port AWS_ALLOW_HTTP=true AWS_REGION=us-east-1
        AWS_ACCESS_KEY_ID=$(sed -n 1p "$credentials")
        AWS_SECRET_ACCESS_KEY=$(sed -n 2p "$credentials")
        export AWS_ACCESS_KEY_ID AWS_SECRET_ACCESS_KEY
        "$@"
    )
}

# The bucket, made once with a signed PUT (`weed mini` makes only the s3
# feature's own).
rehearsal_bucket() {
    local credentials port code
    credentials=$(s3_credentials) || return 1
    port=$(s3_port) || return 1
    code=$(printf 'user = "%s:%s"\n' "$(sed -n 1p "$credentials")" "$(sed -n 2p "$credentials")" \
        | curl -s -o /dev/null -w '%{http_code}' --max-time 10 --aws-sigv4 "aws:amz:us-east-1:s3" --config - \
            -X PUT "http://127.0.0.1:$port/$REHEARSAL_BUCKET") || return 1
    case $code in 200|409) return 0 ;; *) echo "creating s3://$REHEARSAL_BUCKET answered HTTP $code" >&2; return 1 ;; esac
}

feature_rehearsal_configure() {
    local node=$1 credentials port
    if ! node_loss_active s3 || ! declare -F s3_server_ensure > /dev/null; then
        echo "the rehearsal lane needs the s3 feature's object store, and the s3 feature isn't in this run" >&2
        return 1
    fi
    if ! "$relish" snapshot rehearse --help > /dev/null 2>&1; then
        echo "the candidate has no recovery rehearsals (0.4.2 group 5: relish snapshot rehearse)" >&2
        return 1
    fi
    s3_server_ensure || return 1
    rehearsal_bucket || return 1
    credentials=$(s3_credentials) || return 1
    port=$(s3_port) || return 1
    gsh_in "$node" <<GUEST || return 1
set -e
mkdir -p ${REHEARSAL_DROPIN%/*}
umask 077
cat > $REHEARSAL_DROPIN <<'UNIT'
[Service]
Environment=AWS_ENDPOINT=http://host.lima.internal:$port
Environment=AWS_ALLOW_HTTP=true
Environment=AWS_REGION=us-east-1
Environment=AWS_ACCESS_KEY_ID=$(sed -n 1p "$credentials")
Environment=AWS_SECRET_ACCESS_KEY=$(sed -n 2p "$credentials")
UNIT
chmod 600 $REHEARSAL_DROPIN
GUEST
    [ "$node" -eq 1 ] || return 0
    node_loss_btrfs "$node" || return 1
    settings+=("storage.snapshots.upload_url=\"$REHEARSAL_STORE\"" 'node.labels.soak-vault="yes"')
    # shellcheck disable=SC2016  # backticks are Markdown in the record
    meta deviations+ "Node 1's \`[storage.snapshots] upload_url\` is $REHEARSAL_STORE on the s3 feature's SeaweedFS (the rehearsal lane), not the soak's directory; every node's Bun gets the server's address and keys from $REHEARSAL_DROPIN; node label soak-vault on node 1"
}

feature_rehearsal_applied() {
    local directory=$evidence/rehearsal
    mkdir -p "$directory" || return 1
    rehearsal_manifest > "$directory/soak-vault.toml" || return 1
    rel apply --wait --timeout 300s -f "$directory/soak-vault.toml" > "$directory/apply.log" 2>&1
}

# rehearsal_production: soak-vault's `{"instance", "lines"}` on node 1.
rehearsal_production() {
    local instance lines
    instance=$(instances_json 2> /dev/null | node_loss_helper instance soak-vault) || instance=
    lines=$(node_exec 1 soak-vault default 'wc -l < /data/seq' 2> /dev/null | tr -d ' \n') || lines=
    case $lines in ''|*[!0-9]*) lines=null ;; esac
    printf '{"instance": "%s", "lines": %s}\n' "$instance" "$lines"
}

feature_rehearsal_cycle() {
    local index=$1 directory started before after status=0 bound
    [ $(( index % 4 )) -eq 2 ] || return 0
    directory=$evidence/rehearsal
    mkdir -p "$directory" || return 1
    if [ "${down[1]}" = 1 ]; then
        event --phase feature:rehearsal:rehearse --verdict skip --detail "cycle $index: node 1, soak-vault's, is down"
        return 0
    fi
    bound=$([ "${schedule:-full}" = compressed ] && echo 540 || echo 2100)
    started=$(date +%s)
    before=$(rehearsal_production)
    rel_budget=$(( rehearsal_timeout + 120 )) rehearsal_store_env rel --output json snapshot rehearse soak-vault \
        --from "$REHEARSAL_STORE" --timeout "$rehearsal_timeout" --validate "${rehearsal_validate[@]}" \
        > "$directory/run-$index.json" 2> "$directory/run-$index.err" || status=$?
    after=$(rehearsal_production)
    python3 - "$started" "$index" "$status" "$directory/run-$index.json" "$directory/run-$index.err" \
        "$before" "$after" "$bound" >> "$directory/runs.jsonl" <<'PY' || return 1
import json, sys
started, index, status, record_path, error_path, before, after, bound = sys.argv[1:]
try:
    record = json.load(open(record_path))
except (OSError, ValueError):
    record = None
error = open(error_path).read().strip().splitlines()
print(json.dumps({"t": int(started), "cycle": int(index), "exit": int(status), "record": record,
                  "error": error[-1] if error else None, "before": json.loads(before),
                  "after": json.loads(after), "point_bound": int(bound)}, sort_keys=True))
PY
    if [ "$status" -eq 0 ]; then
        feature_done rehearsal rehearse "cycle $index: passed, $(( $(date +%s) - started )) s"
    else
        event --phase feature:rehearsal:rehearse --verdict fail --detail "cycle $index: exit $status: $(tail -n 1 "$directory/run-$index.err")"
    fi
}

feature_rehearsal_budget() {
    if [ $(( $1 % 4 )) -eq 2 ]; then echo $(( rehearsal_timeout + 180 )); else echo 30; fi
}

feature_rehearsal_plan() {
    [ $(( $1 % 4 )) -ne 2 ] || echo feature:rehearsal:rehearse
}

# At every settle and heavy check: the rehearsals so far, and the cluster's
# own list of them; at heavy checks, the store's archives of soak-vault
# (node 1's go there, not to the soak's directory).
feature_rehearsal_collect() {
    local directory=$1 kind=$2
    [ ! -f "$evidence/rehearsal/runs.jsonl" ] || cp "$evidence/rehearsal/runs.jsonl" "$directory/rehearsal-runs.jsonl"
    api_get "$(api_node)" /v1/rehearsals > "$directory/rehearsal-list.json" 2> /dev/null || rm -f "$directory/rehearsal-list.json"
    [ "$kind" = heavy ] || return 0
    rehearsal_store_env rel --output json snapshot list soak-vault --from "$REHEARSAL_STORE" \
        > "$directory/rehearsal-store.json" 2> /dev/null || rm -f "$directory/rehearsal-store.json"
}

feature_rehearsal_teardown() { feature_delete rehearsal soak-vault; }
