# shellcheck shell=bash
# The s3 feature (the soak coverage plan's chunk N, #2646): Parquet export
# to object storage, and SQL search over the bucket. Sourcing this file
# defines functions and does nothing else.
#
# The Mac runs SeaweedFS (`weed mini`, the pinned build scripts/test-s3.sh
# downloads for `make test-s3`) on loopback ports, under
# soak_host_service.py, which stops it when the harness ($$) goes, after the
# run's length plus six hours, or at the finish, whichever is first. It
# keeps its data in $evidence/s3/data until the finish removes it, so a
# resumed run finds the bucket as it was. One bucket, soak-export, with keys
# made for this run ($evidence/s3/.credentials).
#
# Node 1 exports its logs to s3://soak-export/logs instead of the core's
# directory; a systemd drop-in gives its Bun the server's address
# (http://host.lima.internal:PORT, Lima's way to the Mac) and keys, and a
# marker, /var/lib/reliaburger/soak-export/logs.elsewhere, tells the core
# soak to leave node 1's logs to this feature. Each settle and heavy check
# lists node 1's log store and the bucket (soak_features/s3.py judges them
# the way the core judges its own export), and each cycle slot runs
# `relish logs-search` over the bucket from the Mac.
#
# The harness sets evidence, repository, feature_checks_dir, relish, vm,
# down, duration and quiet_tail.
# shellcheck disable=SC2154

S3_BUCKET=soak-export
S3_MARKER=/var/lib/reliaburger/soak-export/logs.elsewhere
S3_DROPIN=/etc/systemd/system/reliaburger.service.d/soak-s3.conf

s3_helper() { python3 "$feature_checks_dir/s3.py" "$@"; }
s3_service() { python3 "$repository/scripts/release/soak_host_service.py" "$@"; }

# The server's five ports (S3, master, volume, filer, admin; SeaweedFS also
# takes each plus 10000 for gRPC), chosen once and kept in metadata.
s3_ports() {
    local ports
    ports=$(meta_get s3_ports)
    if [ -z "$ports" ]; then
        ports=$(python3 -I -c '
import random, socket

def free(port):
    with socket.socket() as probe:
        try:
            probe.bind(("127.0.0.1", port))
        except OSError:
            return False
    return True

chosen = []
while len(chosen) < 5:
    port = random.randrange(10000, 22000)
    if port not in chosen and free(port) and free(port + 10000):
        chosen.append(port)
print(" ".join(map(str, chosen)))') || return 1
        meta s3_ports "$ports"
    fi
    echo "$ports"
}

s3_port() { local ports; ports=$(s3_ports) || return 1; echo "${ports%% *}"; }

# The keys, made once: the key on the first line, the secret on the second.
s3_credentials() {
    local file=$evidence/s3/.credentials
    mkdir -p "$evidence/s3" || return 1
    if [ ! -s "$file" ]; then
        (umask 077; printf 'soak%s\n%s\n' "$(openssl rand -hex 8)" "$(openssl rand -hex 20)" > "$file") || return 1
    fi
    echo "$file"
}

# s3_bucket_status ENDPOINT: the HTTP status a signed GET of the bucket gets.
s3_bucket_status() {
    local file
    file=$(s3_credentials) || return 1
    printf 'user = "%s:%s"\n' "$(sed -n 1p "$file")" "$(sed -n 2p "$file")" \
        | curl -s -o /dev/null -w '%{http_code}' --max-time 5 --aws-sigv4 "aws:amz:us-east-1:s3" --config - \
            "$1/$S3_BUCKET/" || true
}

# Start the server unless it's running, and wait until it serves the bucket.
s3_server_ensure() {
    local directory=$evidence/s3 weed credentials s3_port master_port volume_port filer_port admin_port tries=0
    credentials=$(s3_credentials) || return 1
    read -r s3_port master_port volume_port filer_port admin_port <<< "$(s3_ports)"
    [ -n "$admin_port" ] || return 1
    if ! s3_service alive --dir "$directory"; then
        weed=$("$repository/scripts/test-s3.sh" --fetch-weed) || return 1
        mkdir -p "$directory/data" "$directory/run" || return 1
        # `weed mini` reads the admin keys from these two variables. Telemetry
        # is off: a soak reports nothing to seaweedfs.com.
        AWS_ACCESS_KEY_ID=$(sed -n 1p "$credentials") AWS_SECRET_ACCESS_KEY=$(sed -n 2p "$credentials") \
            s3_service run --dir "$directory" --parent "$$" --max-seconds $(( ${duration:-0} + ${quiet_tail:-0} + 21600 )) \
            -- "$weed" mini -dir="$directory/data" -ip=127.0.0.1 -ip.bind=127.0.0.1 \
            -s3.port="$s3_port" -master.port="$master_port" -volume.port="$volume_port" \
            -filer.port="$filer_port" -admin.port="$admin_port" \
            -filer.localSocket="$directory/run/filer.sock" -s3.localSocket="$directory/run/s3.sock" \
            -webdav=false -s3.port.iceberg=0 -s3.port.lance=0 -master.telemetry=false \
            -bucket="$S3_BUCKET" < /dev/null >> "$directory/server.log" 2>&1 &
    fi
    until [ "$(s3_bucket_status "http://127.0.0.1:$s3_port")" = 200 ]; do
        tries=$(( tries + 1 ))
        [ "$tries" -lt 240 ] || return 1
        sleep 0.5
    done
}

# Node 1 exports its logs to the bucket. Its Bun gets the server's address
# and keys from a drop-in, which the core's daemon-reload and Bun restart
# pick up; the marker takes node 1's logs out of the core's export check.
# Each guest change is taken back if the next one fails.
feature_s3_configure() {
    local node=$1 credentials port
    [ "$node" -eq 1 ] || return 0
    s3_server_ensure || return 1
    credentials=$(s3_credentials) || return 1
    port=$(s3_port) || return 1
    gsh_in 1 <<GUEST || return 1
set -e
undo() {
    rm -f $S3_DROPIN
    rm -f $S3_MARKER
}
trap 'undo' ERR
code=\$(curl -s -o /dev/null -w '%{http_code}' --max-time 10 http://host.lima.internal:$port/ || true)
[ "\$code" != 000 ] || { echo "node 1 can't reach the S3 server at host.lima.internal:$port"; undo; exit 1; }
mkdir -p ${S3_DROPIN%/*} ${S3_MARKER%/*}
umask 077
cat > $S3_DROPIN <<'UNIT'
[Service]
Environment=AWS_ENDPOINT=http://host.lima.internal:$port
Environment=AWS_ALLOW_HTTP=true
Environment=AWS_REGION=us-east-1
Environment=AWS_ACCESS_KEY_ID=$(sed -n 1p "$credentials")
Environment=AWS_SECRET_ACCESS_KEY=$(sed -n 2p "$credentials")
UNIT
chmod 600 $S3_DROPIN
echo "logs go to s3://$S3_BUCKET/logs (the s3 soak feature)" > $S3_MARKER
GUEST
    settings+=("logs.export_path=\"s3://$S3_BUCKET/logs\"")
    # shellcheck disable=SC2016  # backticks are Markdown in the record
    meta deviations+ "Node 1's \`[logs] export_path\` is s3://$S3_BUCKET/logs on a SeaweedFS server on the Mac (127.0.0.1:$port, the guests' host.lima.internal:$port; the s3 feature), not the soak's directory; its Bun gets the address and keys from $S3_DROPIN"
}

# A search over the bucket from the Mac, with the server's keys and nothing
# else of the caller's AWS settings.
s3_search() {
    local credentials port name
    credentials=$(s3_credentials) || return 1
    port=$(s3_port) || return 1
    (
        for name in $(compgen -e); do
            case $name in AWS_*) unset "$name" ;; esac
        done
        AWS_ENDPOINT=http://127.0.0.1:$port AWS_ALLOW_HTTP=true AWS_REGION=us-east-1 \
            AWS_ACCESS_KEY_ID=$(sed -n 1p "$credentials") AWS_SECRET_ACCESS_KEY=$(sed -n 2p "$credentials") \
            with_timeout 120 "$relish" logs-search "s3://$S3_BUCKET/logs/${vm[1]}" "SELECT count(*) AS n FROM logs"
    )
}

feature_s3_cycle() {
    local index=$1 start output rows outcome=ok detail='' status=0
    s3_server_ensure || status=1
    start=$(date +%s)
    if output=$(s3_search 2>&1) && rows=$(s3_helper rows "$output"); then
        :
    else
        outcome=failed rows=null
        detail=$(printf '%s' "$output" | tr '\n' ' ' | cut -c1-400)
        detail=${detail:-relish logs-search printed nothing}
    fi
    s3_service action --dir "$evidence/s3" --kind search --id "c$index-search" --start "$start" --end "$(date +%s)" \
        --outcome "$outcome" --field "rows=$rows" ${detail:+--detail "$detail"} || return 1
    [ "$outcome" = ok ] || return 1
    feature_done s3 search "c$index"
    return "$status"
}

feature_s3_plan() { echo feature:s3:search; }

# Node 1's store, then the bucket, so a file pruned between the two is
# already in the bucket. Without either, the check judges nothing this time.
feature_s3_collect() {
    local directory=$1 listing port credentials
    mkdir -p "$evidence/s3" || return 1
    s3_service drain --dir "$evidence/s3" --out "$directory" --name s3 --harness "$$" || return 1
    s3_server_ensure || return 1
    [ "${down[1]:-0}" = 0 ] || return 0
    listing=$evidence/s3/.listing
    # shellcheck disable=SC2016  # expands in the guest
    gsh 1 'find /var/lib/reliaburger/logs/parquet -maxdepth 1 -name "*.parquet" -type f 2>/dev/null | while read -r file; do
    echo "src logs ${file##*/} $(sha256sum "$file" | cut -d" " -f1)"
done' > "$listing" || return 0
    credentials=$(s3_credentials) || return 1
    port=$(s3_port) || return 1
    s3_helper inventory --endpoint "http://127.0.0.1:$port" --credentials "$credentials" \
        --verified "$evidence/s3/verified" --out "$listing" || return 1
    mv "$listing" "$directory/s3-export.txt"
}

feature_s3_finish() {
    s3_service stop --dir "$evidence/s3"
    rm -rf "$evidence/s3/data" "$evidence/s3/run"
}
