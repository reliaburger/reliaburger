#!/usr/bin/env bash
# The Markdown record quotes values in backticks inside single-quoted formats,
# and guest commands are single-quoted on purpose, to expand in the guest.
# shellcheck disable=SC2016
#
# The clean-machine restore (#2115, the 0.4.2 plan's group 7): every machine
# of a cluster destroyed, and a new cluster on new machines rebuilt from what
# an operator keeps off the cluster: the council's sealed backups, the
# volumes' sealed archives, and the quickstart's bootstrap directory with the
# master key.
#
# On this Mac, with Lima, it:
#   1. starts a SeaweedFS S3 server on loopback (the pinned `weed` that `make
#      test-s3` uses), which the guests reach as host.lima.internal;
#   2. builds a three-node quickstart cluster in a RELIABURGER_HOME of its own
#      (`relish setup --quickstart --nodes 3`, with --development-binaries or
#      whatever setup arguments follow `--`), and gives every node sealed
#      council backups and scheduled volume archives to the bucket, and
#      nodes 2 and 3 a placement label each;
#   3. runs three volume apps: `cr-files` (BusyBox, a tree of files with a
#      hardlink, symlinks, a sparse file, odd modes, an owner and an old
#      modification time) and `cr-redis` on node 2, and `cr-pg` (PostgreSQL)
#      on node 3, and writes known data into each;
#   4. waits for a council backup and an archive of every volume taken after
#      the writes, then writes once more ("late" data, and an app the council
#      backup can't hold yet) and pulls the power on all three VMs and
#      deletes them, disks and all;
#   5. creates three new VMs from the same Lima template and installs on them
#      only what the operator kept: the release's binaries, the master key
#      and the node configuration with the new addresses. No node identity
#      is kept: on this Mac, `relish council recovery-identity` signs one for
#      node 1's name with the root CA backup (#3308), and only that file goes
#      to the first new machine;
#   6. lists the council backups, `relish council recover --from
#      --recovery-identity` on the new node 1, starts it, checks its audit log
#      records the recovery identity, and enrols the other two with join
#      tokens under new names;
#   7. lists each app's archives (`relish snapshot list --from`), times a
#      plain download of the newest one from the target, and restores each
#      app onto the new node holding its label (`relish snapshot restore
#      --to NODE --node-is-off OLD-NODE`), polling `relish move status`;
#   8. checks the data: the file tree byte for byte (contents, modes, owners,
#      times, links, holes), PostgreSQL's rows and Redis's keys by checksum,
#      and that the late writes and the late app are gone; then retires the
#      dead nodes with `relish decommission-node`.
#
# Any mismatch is a FAIL row and the run exits 1. The record has every step,
# the timings (list, download, unpack, start, first good read) and the
# recovery point. Nothing it writes to the evidence directory holds a key or
# a token. The VMs, the server and the cluster home are deleted at the end,
# unless --keep is given; after a failure they're kept for a look, and the
# script prints how to delete them.
#
# Usage:
#   qualify-clean-restore.sh --record FILE [--base-url URL [--qualified-digest SHA]]
#                            [--relish PATH] [--development-binaries DIR]
#                            [--evidence DIR] [--interval SECONDS] [--keep]
#                            [-- SETUP-ARGUMENT...]
#
#   --base-url URL              a candidate: fetch candidate.json (checked against
#                               --qualified-digest) and its macOS relish (checked
#                               against candidate.json), and have setup install the
#                               nodes from it (--release-mirror URL)
#   --relish PATH               the macOS relish to run (default: relish on PATH)
#   --development-binaries DIR  Linux bun and relish for the nodes, as
#                               `relish setup --development-binaries` takes them
#                               (with RELIABURGER_DEV_GUEST_IMAGE and its _SHA256
#                               set, the VMs boot that guest image)
#   --record FILE               the Markdown record (never overwritten)
#   --evidence DIR              transcripts (default: a new directory under TMPDIR)
#   --interval SECONDS          how often backups and archives are taken (default
#                               300; the late writes must land between two)
#
# Exits 0 when every check passed, 1 when one failed and 2 on a usage error.
set -euo pipefail

usage() {
    echo "usage: $0 --record FILE [--base-url URL [--qualified-digest SHA]] [--relish PATH] [--development-binaries DIR] [--evidence DIR] [--interval SECONDS] [--keep] [-- SETUP-ARGUMENT...]" >&2
    exit 2
}
refuse() {
    echo "refusing: $*" >&2
    exit 2
}

relish=relish
base_url=
qualified_digest=
record=
evidence=
binaries=
keep=no
interval=300
setup_args=()
while [[ $# -gt 0 ]]; do
    case $1 in
        --relish) [[ $# -ge 2 ]] || usage; relish=$2; shift 2 ;;
        --base-url) [[ $# -ge 2 ]] || usage; base_url=${2%/}; shift 2 ;;
        --qualified-digest) [[ $# -ge 2 ]] || usage; qualified_digest=$2; shift 2 ;;
        --record) [[ $# -ge 2 ]] || usage; record=$2; shift 2 ;;
        --evidence) [[ $# -ge 2 ]] || usage; evidence=$2; shift 2 ;;
        --development-binaries) [[ $# -ge 2 ]] || usage; binaries=$2; shift 2 ;;
        --interval) [[ $# -ge 2 ]] || usage; interval=$2; shift 2 ;;
        --keep) keep=yes; shift ;;
        --) shift; setup_args=("$@"); break ;;
        -h | --help) sed -n '2,/^set -euo/p' "$0" | sed '$d; s/^# \{0,1\}//'; exit 0 ;;
        *) usage ;;
    esac
done
[[ -n $record ]] || usage
[[ ! -e $record ]] || refuse "$record already exists; records are never overwritten"
[[ -d $(dirname "$record") ]] || refuse "no directory $(dirname "$record") for the record"
[[ $(uname -s) == Darwin ]] || refuse "the lane runs quickstart VMs under Lima on macOS"
[[ -z $base_url || $base_url == https://* ]] || refuse "the base URL must be HTTPS"
[[ -z $base_url || -z $binaries ]] || refuse "--base-url or --development-binaries, not both"
[[ -z $qualified_digest || $qualified_digest =~ ^[0-9a-f]{64}$ ]] ||
    refuse "--qualified-digest must be a SHA-256 in lowercase hex"
[[ $interval =~ ^[0-9]+$ && $interval -ge 60 ]] || refuse "--interval takes whole seconds, at least 60"
[[ -z $binaries || (-x $binaries/bun && -x $binaries/relish) ]] || refuse "--development-binaries needs bun and relish in $binaries"
python3 "$(dirname "$0")/require_python.py"

here=$(cd "$(dirname "$0")" && pwd)
repository=$(cd "$here/../.." && pwd)
helper() { python3 "$here/clean_restore.py" "$@"; }
[[ -n $evidence ]] || evidence=$(mktemp -d "${TMPDIR:-/tmp}/reliaburger-clean-restore.XXXXXX")
mkdir -p "$evidence"
evidence=$(cd "$evidence" && pwd)
# The cluster's home and what the operator keeps hold the master key and the
# administrator token: never under the evidence directory.
# Short, because Lima's and SeaweedFS's sockets live under it and macOS caps
# a socket's path at 104 bytes.
private=$(mktemp -d /tmp/rbcr.XXXXXX)
chmod 700 "$private"
home=$private/home
kept=$private/kept
mkdir -p "$kept/bin" "$kept/config"
candidate_digest=
if [[ -n $base_url ]]; then
    curl -fsSL --retry 3 -o "$evidence/candidate.json" "$base_url/candidate.json" ||
        refuse "no candidate.json at $base_url"
    candidate_digest=$(shasum -a 256 "$evidence/candidate.json" | awk '{print $1}')
    [[ -z $qualified_digest || $candidate_digest == "$qualified_digest" ]] ||
        refuse "candidate.json has SHA-256 $candidate_digest, not the qualified $qualified_digest"
    curl -fsSL --retry 3 -o "$private/relish" "$base_url/relish-macos-aarch64" ||
        refuse "no relish-macos-aarch64 at $base_url"
    chmod 755 "$private/relish"
    python3 "$here/process_runtime.py" verify "$evidence/candidate.json" relish-macos-aarch64 "$private/relish" ||
        refuse "the downloaded relish-macos-aarch64 isn't the candidate's"
    relish=$private/relish
    setup_args=(--release-mirror "$base_url" ${setup_args[@]+"${setup_args[@]}"})
fi
relish=$(command -v "$relish") || refuse "no relish to run"
started=$(date -u +%Y-%m-%dT%H:%M:%SZ)
run_id=$(od -An -N3 -tx1 /dev/urandom | tr -d ' \n')
bucket=clean-restore
# The torture history (#3421): notes only, with no say in the result.
history_tool=$here/torture_history.py
history_log=$evidence/history.jsonl
# shellcheck source=scripts/release/sustained/history.sh
. "$here/sustained/history.sh"
# shellcheck source=scripts/release/restore_history.sh
. "$here/restore_history.sh"
volumes_url=s3://$bucket/volumes
council_url=s3://$bucket/council

say() { printf '%s %s\n' "$(date -u +%H:%M:%S)" "$*"; }
now() { date +%s; }
now_ms() { python3 -c 'import time; print(int(time.time() * 1000))'; }
rows=()
failures=0
row() { # NAME PASS|FAIL|INFO DETAIL
    local detail=${3//|//}
    rows+=("| $1 | $2 | ${detail//$'\n'/ } |")
    say "$2: $1: $3"
    if [[ $2 == FAIL ]]; then failures=$((failures + 1)); fi
}
timings=()
timing() { timings+=("| $1 | $2 s |"); say "timing: $1: $2 s"; }
die() {
    row "$1" FAIL "$2"
    finish
}
with_timeout() {
    perl -e '
        my $seconds = shift;
        my $pid = fork() // die "fork: $!\n";
        if ($pid == 0) { setpgrp(0, 0); exec(@ARGV) or die "exec: $!\n"; }
        sub stop { kill("KILL", -$pid); waitpid($pid, 0); exit($_[0]); }
        $SIG{ALRM} = sub { stop(124) };
        $SIG{TERM} = sub { stop(143) };
        alarm($seconds);
        waitpid($pid, 0);
        exit($? >> 8);' "$@"
}
wait_until() { # SECONDS COMMAND...
    local deadline=$(($(now) + $1))
    shift
    until "$@" >/dev/null 2>&1; do
        [[ $(now) -lt $deadline ]] || return 1
        sleep 2
    done
}

# --- ports and the object store ---------------------------------------------
free_ports() { # COUNT: COUNT free loopback ports, each with its +10000 free too
    python3 -I -c '
import random, socket, sys
def free(port):
    with socket.socket() as probe:
        try:
            probe.bind(("127.0.0.1", port))
        except OSError:
            return False
    return True
chosen = []
while len(chosen) < int(sys.argv[1]):
    port = random.randrange(12000, 21000)
    if port not in chosen and free(port) and free(port + 10000):
        chosen.append(port)
print(" ".join(map(str, chosen)))' "$1"
}
# Three API ports in a row for the quickstart (node N is api_port + N - 1).
api_port=$(python3 -I -c '
import random, socket
def free(port):
    with socket.socket() as probe:
        try:
            probe.bind(("127.0.0.1", port))
        except OSError:
            return False
    return True
while True:
    base = random.randrange(21000, 29000)
    if all(free(port) for port in range(base, base + 3)):
        print(base)
        break')
read -r ingress_port registry_port s3_port master_port volume_port filer_port admin_port <<<"$(free_ports 7)"
credentials=$private/s3.credentials
(umask 077; printf 'cr%s\n%s\n' "$(openssl rand -hex 8)" "$(openssl rand -hex 20)" >"$credentials")
s3_key=$(sed -n 1p "$credentials")
s3_secret=$(sed -n 2p "$credentials")

s3() { # relish on the Mac against the bucket, with no other AWS settings of the caller's
    (
        for name in $(compgen -e); do
            case $name in AWS_*) unset "$name" ;; esac
        done
        AWS_ENDPOINT=http://127.0.0.1:$s3_port AWS_ALLOW_HTTP=true AWS_REGION=us-east-1 \
            AWS_ACCESS_KEY_ID=$s3_key AWS_SECRET_ACCESS_KEY=$s3_secret "$@"
    )
}

# --- the cluster's tools -----------------------------------------------------
export RELIABURGER_HOME=$home RELIABURGER_NO_MODIFY_PATH=1
r() { with_timeout 330 "$relish" "$@"; }
limactl=
vm=(none)  # Lima names, 1-based
node=()    # node names
address=() # addresses on the shared network
gsh() { local index=$1; shift; with_timeout 180 "$limactl" shell --workdir / "${vm[index]}" sudo bash -c "$*"; }
gsh_in() { local index=$1; shift; with_timeout 300 "$limactl" shell --workdir / "${vm[index]}" sudo bash -s -- "$@"; }
gput() { # INDEX SOURCE DESTINATION MODE
    "$limactl" copy "$2" "${vm[$1]}:/tmp/rb-file" >/dev/null &&
        gsh "$1" "install -D -m $4 -o root -g root /tmp/rb-file $3 && rm -f /tmp/rb-file"
}
new_vms=()
poller=
cleanup() {
    [[ -z $poller ]] || kill "$poller" 2>/dev/null || true
    if [[ $keep == yes || $failures -gt 0 ]]; then
        echo "kept for a look: RELIABURGER_HOME=$home LIMA_HOME=$home/lima; delete with:" >&2
        echo "  LIMA_HOME=$home/lima $limactl delete --force ${vm[*]:1} ${new_vms[*]-}; python3 $here/soak_host_service.py stop --dir $private/s3; rm -rf $private" >&2
        return
    fi
    # A run that's stopped may have a setup or a VM start under way. Each is
    # this shell's own child, and with_timeout takes its whole group down.
    pkill -TERM -P "$$" 2>/dev/null || true
    [[ -n $limactl ]] || limactl=$(ls "$home"/tools/lima-*/bin/limactl 2>/dev/null | head -1) || true
    if [[ -n $limactl ]]; then
        # Every VM in this run's own LIMA_HOME, also one whose name it hasn't read yet.
        export LIMA_HOME=$home/lima
        local name
        for name in $("$limactl" list --format '{{.Name}}' 2>/dev/null || true); do
            "$limactl" delete --force "$name" >/dev/null 2>&1 || true
        done
    fi
    python3 "$here/soak_host_service.py" stop --dir "$private/s3" >/dev/null 2>&1 || true
    rm -rf "$private"
}
trap cleanup EXIT
trap 'exit 143' TERM HUP
trap 'exit 130' INT

finish() {
    local verdict=PASS
    rh_close
    [[ $failures -eq 0 ]] || verdict=FAIL
    {
        echo "# Clean-machine restore ($verdict)"
        echo
        printf 'Started %s, finished %s. Verdict: **%s** (%d failed).\n\n' "$started" \
            "$(date -u +%Y-%m-%dT%H:%M:%SZ)" "$verdict" "$failures"
        printf -- '- relish: `%s` (%s)\n' "$relish" "$("$relish" --version 2>/dev/null | head -1)"
        [[ -z $base_url ]] || printf -- '- Candidate: `%s/candidate.json`, SHA-256 `%s`\n' "$base_url" "$candidate_digest"
        printf -- '- Node binaries: %s\n' "${binaries:-the release that relish installs}"
        printf -- '- Setup arguments: `%s`\n' "${setup_args[*]:-none}"
        printf -- '- Object store: SeaweedFS on 127.0.0.1:%s (the guests'"'"' host.lima.internal), bucket `%s`\n' \
            "$s3_port" "$bucket"
        printf -- '- Evidence: `%s`\n\n' "$evidence"
        echo "| Check | Result | Detail |"
        echo "|---|---|---|"
        printf '%s\n' ${rows[@]+"${rows[@]}"}
        echo
        echo "## Timings"
        echo
        echo "| Step | Took |"
        echo "|---|---|"
        printf '%s\n' ${timings[@]+"${timings[@]}"}
        if [[ -s $evidence/recovery-point.md ]]; then
            echo
            echo "## Recovery point"
            echo
            cat "$evidence/recovery-point.md"
        fi
    } >"$record"
    say "record: $record"
    [[ $failures -eq 0 ]] || exit 1
    exit 0
}

# --- 1. the object store -------------------------------------------------------
weed=$("$repository/scripts/test-s3.sh" --fetch-weed) || die "object store" "could not fetch the pinned weed"
mkdir -p "$private/s3/data" "$private/s3/run"
AWS_ACCESS_KEY_ID=$s3_key AWS_SECRET_ACCESS_KEY=$s3_secret \
    python3 "$here/soak_host_service.py" run --dir "$private/s3" --parent "$$" --max-seconds 14400 \
    -- "$weed" mini -dir="$private/s3/data" -ip=127.0.0.1 -ip.bind=127.0.0.1 \
    -s3.port="$s3_port" -master.port="$master_port" -volume.port="$volume_port" \
    -filer.port="$filer_port" -admin.port="$admin_port" \
    -filer.localSocket="$private/s3/run/filer.sock" -s3.localSocket="$private/s3/run/s3.sock" \
    -webdav=false -s3.port.iceberg=0 -s3.port.lance=0 -master.telemetry=false \
    -bucket="$bucket" </dev/null >"$evidence/s3-server.log" 2>&1 &
bucket_ready() {
    [[ $(printf 'user = "%s:%s"\n' "$s3_key" "$s3_secret" | curl -s -o /dev/null -w '%{http_code}' \
        --max-time 5 --aws-sigv4 "aws:amz:us-east-1:s3" --config - "http://127.0.0.1:$s3_port/$bucket/") == 200 ]]
}
wait_until 120 bucket_ready || die "object store" "SeaweedFS never served the bucket"
row "object store" PASS "SeaweedFS on 127.0.0.1:$s3_port, bucket $bucket"

# --- 2. the cluster that will be lost ------------------------------------------
say "building the first cluster"
began=$(now)
setup=(setup --quickstart --nodes 3 --api-port "$api_port" --ingress-port "$ingress_port" --registry-port "$registry_port")
[[ -z $binaries ]] || setup+=(--development-binaries "$binaries")
if ! with_timeout 1800 "$relish" "${setup[@]}" ${setup_args[@]+"${setup_args[@]}"} >"$evidence/setup-a.txt" 2>&1; then
    die "first cluster" "relish setup --quickstart failed: $(tail -3 "$evidence/setup-a.txt" | tr '\n' ' ')"
fi
timing "first cluster: relish setup --quickstart --nodes 3" $(($(now) - began))
state=$home/clusters/laptop/state.json
limactl=$(ls "$home"/tools/lima-*/bin/limactl 2>/dev/null | head -1)
[[ -x $limactl ]] || die "first cluster" "no limactl under $home/tools"
export LIMA_HOME=$home/lima
vm=(none)
node=(none)
address=(none)
while read -r index name ip; do
    vm[index]=$name
    node[index]=$name
    address[index]=$ip
done < <(python3 -c '
import json, sys
for index, node in enumerate(json.load(open(sys.argv[1]))["nodes"], 1):
    print(index, node["name"], node.get("address") or "-")' "$state")
[[ ${#vm[@]} -eq 4 ]] || die "first cluster" "expected three nodes in $state"
rh_open "rb-cr$run_id-2" "rb-cr$run_id-3"
row "first cluster" PASS "${node[1]}, ${node[2]}, ${node[3]} at ${address[1]}, ${address[2]}, ${address[3]}"

# The drop-in gives Bun the bucket's address and keys; node.toml gets backups,
# archives and a placement label. One node at a time keeps the quorum.
dropin() {
    cat <<UNIT
[Service]
Environment=AWS_ENDPOINT=http://host.lima.internal:$s3_port
Environment=AWS_ALLOW_HTTP=true
Environment=AWS_REGION=us-east-1
Environment=AWS_ACCESS_KEY_ID=$s3_key
Environment=AWS_SECRET_ACCESS_KEY=$s3_secret
UNIT
}
dropin >"$private/s3.conf"
labels=(none c a b)
node_ready() { # INDEX
    curl -fsS --max-time 3 --cacert "$home/clusters/laptop/security/identity/root-ca.crt" \
        --connect-to "${node[$1]}:9117:127.0.0.1:$((api_port + $1 - 1))" "https://${node[$1]}:9117/v1/health" >/dev/null
}
# Scheduled snapshots need the volumes on Btrfs, and a quickstart VM's disk
# is ext4: every node gets a 4 GiB Btrfs file, loop-mounted, and `[storage]
# volumes` moves onto it before any volume exists. The new machines keep that
# setting on ext4, so the restores also cross from Btrfs to loop-mounted ext4
# images.
btrfs_volumes=/var/lib/reliaburger-btrfs/volumes
volumes_on_btrfs() { # INDEX
    gsh_in "$1" <<GUEST
set -eu
mount_point=${btrfs_volumes%/volumes}
image=/var/lib/reliaburger-btrfs.img
if [ "\$(stat -f -c %T "\$mount_point" 2>/dev/null)" != btrfs ]; then
    truncate -s 4G "\$image"
    mkfs.btrfs -q "\$image"
    mkdir -p "\$mount_point"
    mount -o loop "\$image" "\$mount_point"
    echo "\$image \$mount_point btrfs loop 0 0" >> /etc/fstab
fi
mkdir -p $btrfs_volumes
stat -f -c %T $btrfs_volumes
GUEST
}
configure() { # INDEX
    local index=$1 settings
    gsh "$index" 'cat /etc/reliaburger/node.toml' >"$evidence/node-a$index.quickstart.toml"
    cp "$evidence/node-a$index.quickstart.toml" "$private/node-a$index.toml"
    settings=(
        "cluster.backup.url=\"$council_url\"" "cluster.backup.interval_secs=$interval" cluster.backup.retain=24
        "storage.snapshots.interval_secs=$interval" storage.snapshots.retain=4
        "storage.snapshots.upload_url=\"$volumes_url\"" "storage.volumes=\"$btrfs_volumes\""
    )
    settings+=("node.labels.clean-restore=\"${labels[index]}\"")
    python3 "$here/sustained_check.py" toml-set "$private/node-a$index.toml" "${settings[@]}" >/dev/null
    cp "$private/node-a$index.toml" "$evidence/node-a$index.toml"
    volumes_on_btrfs "$index" >>"$evidence/btrfs-a$index.txt" 2>&1 || return 1
    gput "$index" "$private/s3.conf" /etc/systemd/system/reliaburger.service.d/clean-restore.conf 0600 &&
        gput "$index" "$private/node-a$index.toml" /etc/reliaburger/node.toml 0600 &&
        gsh "$index" 'systemctl daemon-reload && systemctl restart reliaburger.service' &&
        sleep 5 && wait_until 180 node_ready "$index"
}
began=$(now)
for index in 3 2 1; do
    configure "$index" || die "configure the first cluster" "${node[index]} didn't come back after its new node.toml"
done
for index in 1 2 3; do
    backend=$(gsh "$index" "stat -f -c %T $btrfs_volumes" 2>/dev/null || echo unknown)
    echo "${node[index]} $backend" >>"$evidence/volume-backends.txt"
done
timing "configure backups, archives and labels (three Bun restarts)" $(($(now) - began))
row "configure the first cluster" PASS "backups to $council_url and archives to $volumes_url every $interval s; volumes: $(tr '\n' ' ' <"$evidence/volume-backends.txt")"

# --- 3. the apps and their data ------------------------------------------------
cat >"$evidence/apps.toml" <<'TOML'
[app.cr-files]
image = "public.ecr.aws/docker/library/busybox:1.37"
memory = "32Mi"
command = ["sh", "-c", """
set -e
if [ ! -f /data/.written ]; then
    mkdir -p /data/dir/sub /data/empty
    head -c 16777216 /dev/urandom > /data/blob.bin
    i=0
    while [ $i -lt 200 ]; do echo "file $i" > /data/dir/f$i.txt; i=$((i + 1)); done
    ln -s blob.bin /data/link-to-blob
    ln -s /etc/hostname /data/link-outside
    ln /data/dir/f1.txt /data/dir/sub/hard-f1.txt
    dd if=/dev/urandom of=/data/sparse.bin bs=4096 count=1 seek=2560 2>/dev/null
    chmod 0640 /data/dir/f2.txt
    chmod 4755 /data/dir/f3.txt
    chmod 1777 /data/dir/sub
    chown 1234:5678 /data/dir/f4.txt
    touch -d '2020-01-02 03:04:05' /data/dir/f5.txt
    sync
    touch /data/.written
fi
exec sleep 2147483647
"""]

[app.cr-files.placement]
required = ["clean-restore=a"]

[[app.cr-files.volumes]]
path = "/data"
size = "256Mi"

[app.cr-redis]
image = "public.ecr.aws/docker/library/redis:7-alpine"
memory = "128Mi"
command = ["redis-server", "--appendonly", "yes", "--dir", "/data"]

[app.cr-redis.placement]
required = ["clean-restore=a"]

[[app.cr-redis.volumes]]
path = "/data"
size = "128Mi"

[app.cr-pg]
image = "public.ecr.aws/docker/library/postgres:17-alpine"
memory = "256Mi"
env = { POSTGRES_PASSWORD = "clean-restore-drill", PGDATA = "/var/lib/postgresql/data/pgdata" }

[app.cr-pg.placement]
required = ["clean-restore=b"]

[[app.cr-pg.volumes]]
path = "/var/lib/postgresql/data"
size = "512Mi"
TOML
# cr-one lives on node 1, whose name and identity the first new machine
# takes: the council sees its home come back, empty.
cat >"$evidence/one.toml" <<'TOML'
[app.cr-one]
image = "public.ecr.aws/docker/library/busybox:1.37"
memory = "16Mi"
command = ["sh", "-c", "[ -f /data/marker ] || { head -c 32 /dev/urandom | od -An -tx1 | tr -d ' \\n' > /data/marker; sync; }; exec sleep 2147483647"]

[app.cr-one.placement]
required = ["clean-restore=c"]

[[app.cr-one.volumes]]
path = "/data"
size = "64Mi"
TOML
# The apps whose homes die for good, and all four.
apps=(cr-files cr-redis cr-pg)
all_apps=(cr-one cr-files cr-redis cr-pg)
# Bash 3.2 (macOS's) has no associative arrays.
app_volume() { case $1 in cr-pg) echo /var/lib/postgresql/data ;; *) echo /data ;; esac; }
app_node() { case $1 in cr-one) echo 1 ;; cr-pg) echo 3 ;; *) echo 2 ;; esac; }

app_running() { # APP [NODE]: an instance running, on NODE if given
    r apps -o json 2>/dev/null | python3 -c '
import json, sys
app, node = sys.argv[1], (sys.argv[2:] or [None])[0]
data = json.load(sys.stdin)
if isinstance(data, dict):
    data = data.get("data", data)
rows = data if isinstance(data, list) else data.get("apps", data.get("rows", []))
for row in rows:
    if row.get("app", row.get("name")) == app and row.get("namespace", "default") == "default":
        running = row.get("running") or 0
        sys.exit(0 if running >= 1 and (node is None or node in row.get("nodes", [])) else 1)
sys.exit(1)' "$@"
}
# relish exec APP -- COMMAND...: the command's own output only; relish's
# line naming the instance, and any error, go to exec.stderr.
x() { r exec "$@" 2>>"$evidence/exec.stderr"; }

began=$(now)
deployed=$(rh_call deploy 'apps=[{"namespace":"default","app":"cr-files"},{"namespace":"default","app":"cr-redis"},{"namespace":"default","app":"cr-pg"},{"namespace":"default","app":"cr-one"}]')
r apply "$evidence/apps.toml" >"$evidence/apply-a.txt" 2>&1 && r apply "$evidence/one.toml" >>"$evidence/apply-a.txt" 2>&1 ||
    die "apps" "relish apply failed: $(tail -3 "$evidence/apply-a.txt" | tr '\n' ' ')"
for app in "${all_apps[@]}"; do
    wait_until 600 app_running "$app" || die "apps" "$app never ran: $(r apps 2>&1 | tail -5 | tr '\n' ' ')"
done
timing "apps running (image pulls included)" $(($(now) - began))
rh_done "$deployed" 0
r inspect cr-files -o json >"$evidence/inspect-a-files.json" 2>&1 || true
row "apps" PASS "cr-one on ${node[1]}, cr-files and cr-redis on ${node[2]}, cr-pg on ${node[3]}"

files_listing() { # OUT
    r exec cr-files -- sh -c "$(helper tree-script)" sh /data >"$1" 2>"$1.err"
}
pg() { x cr-pg -- psql -U postgres -v ON_ERROR_STOP=1 -tAc "$1"; }
pg_sum() { pg 'SELECT count(*) || '"' '"' || md5(string_agg(v, '"','"' ORDER BY id)) FROM drill'; }
redis_sum() {
    x cr-redis -- sh -c 'printf "%s " "$(redis-cli DBSIZE)"; seq 1 2000 | sed "s/^/k/" | xargs redis-cli MGET | md5sum | cut -d" " -f1'
}
pg_ready() { pg 'SELECT 1' >/dev/null 2>&1; }
began=$(now)
wait_until 120 test -n "$(x cr-files -- ls /data/.written 2>/dev/null)" || true
wait_until 180 pg_ready || die "write data" "PostgreSQL never answered"
# The image's entrypoint runs a temporary server while it initialises, so
# the first answers can come from one that's about to stop: the write is
# repeated until it lands whole.
pg_write() {
    pg 'DROP TABLE IF EXISTS drill; CREATE TABLE drill (id int PRIMARY KEY, v text NOT NULL); INSERT INTO drill SELECT g, md5(g::text) FROM generate_series(1, 20000) g; CHECKPOINT' \
        >>"$evidence/pg-write.txt" 2>&1
}
wait_until 180 pg_write || die "write data" "PostgreSQL: $(tail -2 "$evidence/pg-write.txt" | tr '\n' ' ')"
x cr-redis -- sh -c 'seq 1 2000 | sed "s/.*/SET k& v&-$(date +%s)/" | redis-cli >/dev/null && redis-cli SAVE' \
    >"$evidence/redis-write.txt" 2>&1 || die "write data" "Redis: $(tail -2 "$evidence/redis-write.txt" | tr '\n' ' ')"
data_read_ms=$(now_ms)
wait_until 60 files_listing "$evidence/files-before.tsv" || die "write data" "couldn't list cr-files' volume: $(tail -2 "$evidence/files-before.tsv.err")"
grep -q $'^./.written\t' "$evidence/files-before.tsv" || die "write data" "cr-files never finished writing its tree"
pg_sum >"$evidence/pg-before.txt" || die "write data" "PostgreSQL's checksum failed"
redis_sum >"$evidence/redis-before.txt" || die "write data" "Redis's checksum failed"
one_marker() { x cr-one -- cat /data/marker 2>/dev/null; }
wait_until 60 one_marker || die "write data" "cr-one never wrote its marker"
one_marker >"$evidence/one-before.txt"
rh_data "$data_read_ms" before
sleep 2
written=$(now)
timing "write the known data" $((written - began))
row "write data" PASS "cr-one: marker $(cat "$evidence/one-before.txt"); cr-files: $(wc -l <"$evidence/files-before.tsv" | tr -d ' ') entries; cr-pg: $(cat "$evidence/pg-before.txt"); cr-redis: $(cat "$evidence/redis-before.txt")"

# --- 4. wait for a backup and archives taken after the writes, then lose it all --
newest_archive() { # APP: EPOCH MANIFEST NODE BYTES of the newest archive, or fail
    s3 "$relish" snapshot list "$1" --from "$volumes_url" -o json >"$evidence/list-a-$1.json" 2>&1 &&
        helper newest "$evidence/list-a-$1.json" "$(app_volume "$1")"
}
archived_after_writes() { # APP
    local found
    found=$(newest_archive "$1") || return 1
    [[ ${found%% *} -ge $written ]]
}
backups() { s3 "$relish" council backups --from "$council_url" 2>/dev/null | grep -o 'council-e[^ ]*' | sort -u; }
backups >"$evidence/backups-at-writes.txt" || true
new_backup() { [[ -n $(comm -13 "$evidence/backups-at-writes.txt" <(backups)) ]]; }
began=$(now)
for app in "${all_apps[@]}"; do
    wait_until $((interval * 3)) archived_after_writes "$app" ||
        die "archives after the writes" "no archive of $app newer than the writes after $(($(now) - began)) s"
done
wait_until $((interval * 3)) new_backup || die "a council backup after the writes" "none after $(($(now) - began)) s"
timing "wait for archives and a council backup after the writes" $(($(now) - began))
rh_archives() { # BEGAN-MS: the newest archive of each app, and every council backup
    local app taken manifest name
    for app in "${all_apps[@]}"; do
        read -r taken manifest _ < <(newest_archive "$app") && rh_archive "$1" "$app" "$taken" "$manifest"
    done
    for name in $(backups); do rh_council_backup "$1" "$name"; done
    return 0
}
rh_archives "$(now_ms)"
row "archives and a backup after the writes" PASS "$(backups | wc -l | tr -d ' ') council backups; newest archives listed in list-a-*.json"

# The late writes: each must be lost, as nothing archives or backs them up
# before the power goes.
late_ms=$(now_ms)
pg "CREATE TABLE late AS SELECT 1 AS id" >/dev/null 2>&1 || die "late writes" "PostgreSQL"
x cr-redis -- redis-cli SET late 1 >/dev/null 2>&1 || die "late writes" "Redis"
x cr-files -- sh -c 'echo late > /data/late.txt && sync' >/dev/null 2>&1 || die "late writes" "cr-files"
cat >"$evidence/late.toml" <<'TOML'
[app.cr-late]
image = "public.ecr.aws/docker/library/busybox:1.37"
memory = "16Mi"
command = ["sleep", "2147483647"]
TOML
for app in "${apps[@]}"; do rh_late "$app" "$late_ms" 1; done
deployed=$(rh_call deploy 'apps=[{"namespace":"default","app":"cr-late"}]')
r apply "$evidence/late.toml" >"$evidence/apply-late.txt" 2>&1 || die "late writes" "relish apply cr-late"
rh_done "$deployed" 0
late=$(now)
row "late writes" PASS "a table, a key, a file and an app, $((late - written)) s after the known data"

# What the operator keeps: the bootstrap directory (the master key, the root
# CA backup, the administrator token), the age identity that opens the root
# backup, and the release's files, which on a real loss they'd download
# again. Not node 1's identity: a recovery identity replaces it (#3308).
cp -R "$home/clusters/laptop/security" "$kept/security"
rm -rf "$kept/security/identity"
cp -R "$home/root-backup-keys" "$kept/root-backup-keys"
"$limactl" copy "${vm[1]}:/usr/local/bin/bun" "$kept/bin/bun" >/dev/null
"$limactl" copy "${vm[1]}:/usr/local/bin/relish" "$kept/bin/relish" >/dev/null
gsh 1 'cat /etc/systemd/system/reliaburger.service' >"$kept/config/reliaburger.service"
for index in 1 2 3; do
    cp "$LIMA_HOME/${vm[index]}/lima.yaml" "$kept/config/lima-$index.yaml"
    cp "$private/node-a$index.toml" "$kept/config/node-$index.toml"
done
old_node=("${node[@]}")
old_address=("${address[@]}")

# Pull the power, then delete the machines, disks and all.
say "destroying ${vm[1]} ${vm[2]} ${vm[3]}"
lost=$(rh_destroy)
destroyed=$(now)
# `wait` names its jobs: the object store's supervisor is a job of this shell too.
jobs_started=()
for index in 1 2 3; do
    with_timeout 120 "$limactl" stop --force "${vm[index]}" >>"$evidence/destroy.txt" 2>&1 &
    jobs_started+=($!)
done
wait "${jobs_started[@]}" || true
for index in 1 2 3; do with_timeout 120 "$limactl" delete --force "${vm[index]}" >>"$evidence/destroy.txt" 2>&1 || true; done
for index in 1 2 3; do
    [[ ! -e $LIMA_HOME/${vm[index]} ]] || die "destroy" "${vm[index]}'s disk is still there"
done
rh_destroyed "$lost"
timing "destroy: power off and delete three VMs" $(($(now) - destroyed))
row "destroy" PASS "three VMs powered off and deleted $((destroyed - late)) s after the late writes"
s3 "$relish" council backups --from "$council_url" >"$evidence/backups-at-loss.txt" 2>&1 || true
for app in "${all_apps[@]}"; do newest_archive "$app" >"$evidence/newest-at-loss-$app.txt" || true; done
# Nothing makes another one from here on: these are all there is to restore from.
rh_archives "$(now_ms)"

# --- 5. new machines -------------------------------------------------------------
say "building new machines"
began=$(now)
new_prefix=rb-cr$run_id
for index in 1 2 3; do
    new_vms+=("$new_prefix-$index")
    with_timeout 300 "$limactl" create --name "$new_prefix-$index" --tty=false "$kept/config/lima-$index.yaml" \
        >"$evidence/create-b$index.txt" 2>&1 || die "new machines" "limactl create $new_prefix-$index"
done
# A new VZ VM sometimes hangs before its first console line and never gets
# an address. Quickstart's watchdog restarts such a VM once, after 30 s of
# silence; this does the same after 60 s.
start_vm() { # INDEX
    local name=$new_prefix-$1 log=$evidence/create-b$1.txt waited=0 pid
    with_timeout 600 "$limactl" start "$name" >>"$log" 2>&1 &
    pid=$!
    while kill -0 "$pid" 2>/dev/null; do
        sleep 5
        waited=$((waited + 5))
        if [[ $waited -ge 60 && ! -s $LIMA_HOME/$name/serialv.log && ! -s $LIMA_HOME/$name/serial.log ]]; then
            kill -TERM "$pid" 2>/dev/null || true
            wait "$pid" 2>/dev/null || true
            echo "--- no console output after $waited s: restarting $name once" >>"$log"
            with_timeout 120 "$limactl" stop --force "$name" >>"$log" 2>&1 || true
            with_timeout 600 "$limactl" start "$name" >>"$log" 2>&1 || return 1
            echo "$name" >>"$evidence/restarted-vms.txt"
            return 0
        fi
    done
    wait "$pid"
}
jobs_started=()
for index in 1 2 3; do
    start_vm "$index" &
    jobs_started+=($!)
done
for job in "${jobs_started[@]}"; do
    wait "$job" || die "new machines" "limactl start failed twice: see create-b*.txt"
done
[[ ! -s $evidence/restarted-vms.txt ]] ||
    row "new machines: Lima" INFO "restarted once, silent on its console for 60 s: $(tr '\n' ' ' <"$evidence/restarted-vms.txt")"
vm=(none ${new_vms[@]+"${new_vms[@]}"})
node=(none "${old_node[1]}" "$new_prefix-2" "$new_prefix-3")
for index in 1 2 3; do
    address[index]=$(gsh "$index" "ip -4 -o addr show scope global | awk 'NR == 1 { split(\$4, a, \"/\"); print a[1] }'" 2>/dev/null || true)
    [[ -n ${address[index]} ]] || die "new machines" "${vm[index]} has no address on the shared network"
done
timing "new machines: create and boot three VMs" $(($(now) - began))
row "new machines" PASS "${vm[1]} (node ${node[1]}), ${vm[2]}, ${vm[3]} at ${address[1]}, ${address[2]}, ${address[3]}"

# The first new machine has no node identity, and no member is left to issue
# one. The operator signs a recovery identity for node 1's name here, offline,
# with the root CA backup: the backup never goes to a machine.
began=$(now)
root_keys=("$kept"/root-backup-keys/root-*.age-identity)
[[ -f ${root_keys[0]} ]] || die "recovery identity" "no age identity for the root backup in $kept/root-backup-keys"
"$relish" council recovery-identity --root-backup "$kept/security/root-ca-backup.age" \
    --identity "${root_keys[0]}" --node-id "${node[1]}" --ttl 1h \
    --out "$private/recovery-identity.pem" -o json >"$evidence/recovery-identity.json" 2>"$evidence/recovery-identity.err" ||
    die "recovery identity" "$(tail -3 "$evidence/recovery-identity.err" | tr '\n' ' ')"
fingerprint=$(python3 -c 'import json, sys; print(json.load(open(sys.argv[1]))["root_fingerprint"])' "$evidence/recovery-identity.json")
timing "relish council recovery-identity (offline, on the operator's machine)" $(($(now) - began))
row "recovery identity" PASS "${node[1]}, signed by root $fingerprint, valid for an hour"

began=$(now)
peers="${address[1]},${address[2]},${address[3]}"
install_node() { # INDEX
    local index=$1 join=()
    [[ $index -eq 1 ]] || join=(--join "${address[1]}")
    helper node-toml "$kept/config/node-$index.toml" "$private/node-b$index.toml" --name "${node[index]}" \
        --address "${address[index]}" --peers "$peers" ${join[@]+"${join[@]}"} || return 1
    cp "$private/node-b$index.toml" "$evidence/node-b$index.toml"
    gput "$index" "$kept/bin/bun" /usr/local/bin/bun 0755 &&
        gput "$index" "$kept/bin/relish" /usr/local/bin/relish 0755 &&
        gput "$index" "$kept/config/reliaburger.service" /etc/systemd/system/reliaburger.service 0644 &&
        gput "$index" "$private/s3.conf" /etc/systemd/system/reliaburger.service.d/clean-restore.conf 0600 &&
        gput "$index" "$kept/security/master.key" /etc/reliaburger/master.key 0600 &&
        gput "$index" "$private/node-b$index.toml" /etc/reliaburger/node.toml 0600 &&
        gsh "$index" "mkdir -p $btrfs_volumes" || return 1
    [[ $index -eq 1 ]] || return 0
    # node.toml names the bootstrap file, which seeds only a brand-new
    # cluster: a recovered one ignores it.
    gput 1 "$kept/security/security-bootstrap.json" /etc/reliaburger/security-bootstrap.json 0600 &&
        gput 1 "$private/recovery-identity.pem" /etc/reliaburger/recovery-identity.pem 0600
}
for index in 1 2 3; do
    install_node "$index" || die "install" "couldn't install ${vm[index]}"
done
timing "install the release, the master key and the configuration" $(($(now) - began))
row "install" PASS "node 1 takes ${node[1]}'s name with a recovery identity; nodes 2 and 3 are new"

# --- 6. the council --------------------------------------------------------------
aws_env='export AWS_ENDPOINT=http://host.lima.internal:'"$s3_port"' AWS_ALLOW_HTTP=true AWS_REGION=us-east-1 AWS_ACCESS_KEY_ID='"$s3_key"' AWS_SECRET_ACCESS_KEY='"$s3_secret"
began=$(now)
gsh 1 "$aws_env; relish council backups --from $council_url" >"$evidence/council-backups.txt" 2>&1 ||
    die "council backups" "$(tail -3 "$evidence/council-backups.txt" | tr '\n' ' ')"
timing "list the council backups (on the new node 1)" $(($(now) - began))
began=$(now)
# No backup is named: relish takes the newest it can read, and doesn't say which.
recovered=$(rh_call restore)
if ! gsh 1 "$aws_env; relish council recover --data-dir /var/lib/reliaburger/data --from $council_url \
    --master-key /etc/reliaburger/master.key --recovery-identity /etc/reliaburger/recovery-identity.pem \
    --identity-dir /etc/reliaburger/identity; status=\$?; rm -f /etc/reliaburger/recovery-identity.pem; exit \$status" \
    >"$evidence/council-recover.txt" 2>&1; then
    die "council recover" "$(tail -3 "$evidence/council-recover.txt" | tr '\n' ' ')"
fi
rm -f "$private/recovery-identity.pem"
timing "relish council recover --from (download, unseal, write)" $(($(now) - began))
began=$(now)
gsh 1 'systemctl daemon-reload && systemctl enable --now reliaburger.service' >/dev/null 2>&1 ||
    die "start node 1" "systemctl"
leader_up() { r council status -o json >"$evidence/council-b1.json" 2>&1 && python3 "$here/operations.py" council "$evidence/council-b1.json" --voters 1 --epoch-at-least 1 >/dev/null; }
wait_until 300 leader_up || die "start node 1" "no one-voter council on a new epoch: $(python3 "$here/operations.py" council "$evidence/council-b1.json" --voters 1 --epoch-at-least 1 2>&1 | tr '\n' ' ')"
rh_done "$recovered" 0
timing "start the recovered node 1 until it leads" $(($(now) - began))
row "council recover" PASS "${node[1]} leads the recovered council: $(python3 "$here/operations.py" council "$evidence/council-b1.json" --voters 1 --epoch-at-least 1)"
r audit -o json >"$evidence/audit-b1.json" 2>&1 || true
if grep -q '"council.recovery-identity-used"' "$evidence/audit-b1.json"; then
    row "recovery identity audited" PASS "${node[1]}'s audit log records the recovery identity it was started with"
else
    row "recovery identity audited" FAIL "no council.recovery-identity-used record in ${node[1]}'s audit log"
fi

began=$(now)
# Each join token goes to its machine as an owner-only file, and is deleted
# once `relish join` has spent it.
enrol() { # INDEX
    local index=$1
    r join-token create --node-id "${node[index]}" --ttl 15m -o json 2>"$evidence/join-token-$index.err" |
        python3 -c 'import json, sys; print(json.load(sys.stdin)["token"])' >"$private/join-$index.token" || return 1
    gput "$index" "$private/join-$index.token" /etc/reliaburger/join.token 0600 || return 1
    rm -f "$private/join-$index.token"
    gsh "$index" "relish join --token-file /etc/reliaburger/join.token --node-id ${node[index]} \
        --identity-dir /etc/reliaburger/identity --ca-fingerprint $fingerprint https://${address[1]}:9117; status=\$?
        rm -f /etc/reliaburger/join.token; exit \$status" >"$evidence/join-$index.txt" 2>&1 &&
        gsh "$index" 'systemctl daemon-reload && systemctl enable --now reliaburger.service' >/dev/null 2>&1
}
for index in 2 3; do
    enrol "$index" || die "enrol" "${node[index]}: $(tail -3 "$evidence/join-$index.txt" "$evidence/join-token-$index.err" 2>/dev/null | tr '\n' ' ')"
done
for index in 2 3; do
    wait_until 300 node_ready "$index" || die "enrol" "${node[index]} never answered"
done
timing "enrol and start the two new nodes" $(($(now) - began))
r nodes -o json >"$evidence/nodes-after-enrol.json" 2>&1 || true
r council status >"$evidence/council-after-enrol.txt" 2>&1 || true
row "enrol" PASS "${node[2]} and ${node[3]} joined with single-use tokens"
apps_read_ms=$(now_ms)
r apps >"$evidence/apps-recovered.txt" 2>&1 || true
rh_apps "$apps_read_ms"
if grep -q cr-late "$evidence/apps-recovered.txt"; then
    row "the late app is gone" FAIL "cr-late is in the recovered council: a backup taken after it was restored"
else
    row "the late app is gone" PASS "cr-late, applied after the newest backup, isn't in the recovered council"
fi

# --- 7. restores -----------------------------------------------------------------
( while true; do printf '%s\t%s\n' "$(now_ms)" "$(r move status -o json 2>/dev/null | tr -d '\n')"; sleep 1; done ) \
    >"$evidence/move-status.log" 2>/dev/null &
poller=$!
: >"$evidence/recovery-point.md"
{
    echo "| App | Newest archive taken | Lost at | Window |"
    echo "|---|---|---|---|"
} >>"$evidence/recovery-point.md"
restore_app() { # APP [OLD-HOME]: restore APP onto the new node holding its label
    local app=$1 off=${2:-} index taken manifest bytes began began_ms completed_ms
    index=$(app_node "$app")
    began=$(now)
    s3 "$relish" snapshot list "$app" --from "$volumes_url" >"$evidence/list-b-$app.txt" 2>&1 ||
        die "list $app" "$(tail -2 "$evidence/list-b-$app.txt" | tr '\n' ' ')"
    timing "$app: relish snapshot list --from" $(($(now) - began))
    read -r taken manifest _ bytes < <(newest_archive "$app") || die "list $app" "no readable archive"
    printf '| %s | %s | %s | %s s |\n' "$app" "$(date -u -r "$taken" +%H:%M:%SZ)" "$(date -u -r "$destroyed" +%H:%M:%SZ)" \
        $((destroyed - taken)) >>"$evidence/recovery-point.md"
    # A plain download of the same archive by the target, timed: what the
    # restore's own download costs on this path. Keys are stored escaped
    # (`%` included), so the URL escapes them once more.
    local quoted archive got took
    quoted=$(python3 -c 'import sys, urllib.parse; print(urllib.parse.quote(sys.argv[1], safe="/"))' "$manifest")
    archive=$(printf 'user = "%s:%s"\n' "$s3_key" "$s3_secret" | curl -fsS --max-time 30 --aws-sigv4 "aws:amz:us-east-1:s3" \
        --config - "http://127.0.0.1:$s3_port/$bucket/$quoted" | python3 -c 'import json, sys; print(json.load(sys.stdin)["archive"])' || true)
    quoted=$(python3 -c 'import sys, urllib.parse; print(urllib.parse.quote(sys.argv[1], safe="/"))' "$archive")
    gsh "$index" "curl -fsS -o /dev/null -w '%{size_download} %{time_total}\n' --aws-sigv4 aws:amz:us-east-1:s3 \
        --user '$s3_key:$s3_secret' 'http://host.lima.internal:$s3_port/$bucket/$quoted'" >"$evidence/download-$app.txt" 2>&1 || true
    read -r got took <"$evidence/download-$app.txt" || true
    row "$app: download probe" INFO "$got bytes in $took s by ${node[index]} (the manifest says $bytes)"

    local restored
    restored=$(rh_call restore "backup=$manifest")
    began_ms=$(now_ms)
    local command=(snapshot restore "$app" --from "$volumes_url" --to "${node[index]}")
    [[ -z $off ]] || command+=(--node-is-off "$off")
    # relish reads the store to pick the archives, with its own credentials.
    if ! s3 with_timeout 330 "$relish" "${command[@]}" >"$evidence/restore-$app.txt" 2>&1; then
        die "restore $app" "$(tail -3 "$evidence/restore-$app.txt" | tr '\n' ' ')"
    fi
    wait_until 900 restore_ended "$app" || die "restore $app" "still $(helper phases "$evidence/move-status.log" "$app" 2>&1 | tr '\n' ' ') after 900 s"
    helper phases "$evidence/move-status.log" "$app" >"$evidence/phases-$app.json"
    grep -q '"phase": "completed"' "$evidence/phases-$app.json" || die "restore $app" "ended without completing: $(cat "$evidence/phases-$app.json")"
    rh_done "$restored" 0
    completed_ms=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["seen"]["completed"])' "$evidence/phases-$app.json")
    timing "$app: restore, requested to completed (download, check, unpack, activate)" \
        "$(python3 -c 'import sys; print(round((int(sys.argv[2]) - int(sys.argv[1])) / 1000, 1))' "$began_ms" "$completed_ms")"
    row "$app: restore" PASS "$(python3 -c '
import json, sys
found = json.load(open(sys.argv[1]))
seen = found["seen"]
first = min(seen.values())
print(", ".join(f"{phase} +{(at - first) / 1000:.1f} s" for phase, at in sorted(seen.items(), key=lambda item: item[1])))' "$evidence/phases-$app.json")"
}
restore_ended() { helper phases "$evidence/move-status.log" "$1" | grep -Eq '"phase": "(completed|cancelled|recovery-required|released)"'; }
started_on_target() { # APP
    local began index
    index=$(app_node "$1")
    began=$(now)
    wait_until 600 app_running "$1" "${node[index]}" || die "$1: start" "not running on ${node[index]} 600 s after its restore"
    timing "$1: restore completed to running" $(($(now) - began))
}

# cr-one's home has its old name, so the council sees it alive: the new
# machine starts cr-one on a new, empty volume. Stop it, restore it onto its
# own home and start it again, as the manual says.
if wait_until 300 app_running cr-one "${node[1]}"; then
    found=$(one_marker || true)
    if [[ $found == "$(cat "$evidence/one-before.txt")" ]]; then
        row "cr-one: its home came back empty" FAIL "the new ${node[1]} already holds cr-one's old marker: nothing should have put it there"
    else
        row "cr-one: its home came back empty" INFO "the new ${node[1]} started cr-one on a new, empty volume (it wrote a new marker), as the manual warns"
    fi
else
    row "cr-one: its home came back empty" INFO "cr-one didn't start on the new ${node[1]} within 300 s"
fi
r stop cr-one >"$evidence/stop-one.txt" 2>&1 || die "cr-one: stop" "$(tail -2 "$evidence/stop-one.txt" | tr '\n' ' ')"
one_stopped() { ! app_running cr-one; }
wait_until 120 one_stopped || die "cr-one: stop" "still running 120 s after relish stop"
restore_app cr-one
r apply "$evidence/one.toml" >"$evidence/apply-one.txt" 2>&1 || die "cr-one: apply" "$(tail -2 "$evidence/apply-one.txt" | tr '\n' ' ')"
started_on_target cr-one
marker_read_ms=$(now_ms)
if wait_until 60 one_marker; then
    one_marker >"$evidence/one-after.txt" || true
    rh_contents default/cr-one/marker "$marker_read_ms" "$(cat "$evidence/one-after.txt")" 1
fi
if wait_until 60 one_marker && cmp -s "$evidence/one-before.txt" <(one_marker); then
    row "cr-one: marker" PASS "$(cat "$evidence/one-before.txt"), as written"
else
    row "cr-one: marker" FAIL "before $(cat "$evidence/one-before.txt"), after $(one_marker | tr '\n' ' ')"
fi
r volumes >"$evidence/volumes-after-one.txt" 2>&1 || true

for app in "${apps[@]}"; do
    restore_app "$app" "${old_node[$(app_node "$app")]}"
    started_on_target "$app"
done

# --- 8. the data ------------------------------------------------------------------
check_files() {
    files_listing "$evidence/files-after.tsv" || return 2
    helper tree-compare "$evidence/files-before.tsv" "$evidence/files-after.tsv" >"$evidence/files-compare.txt"
}
data_read_ms=$(now_ms)
began=$(now)
until check_files; do
    status=$?
    [[ $status -eq 2 && $(($(now) - began)) -lt 180 ]] || break
    sleep 2
done
if [[ -s $evidence/files-compare.txt ]] && grep -q '^identical' "$evidence/files-compare.txt"; then
    timing "cr-files: running to first good read" $(($(now) - began))
    row "cr-files: byte for byte" PASS "$(cat "$evidence/files-compare.txt"); late.txt absent"
else
    row "cr-files: byte for byte" FAIL "$(head -c 600 "$evidence/files-compare.txt" 2>/dev/null | tr '\n' ';')"
fi
began=$(now)
wait_until 180 pg_ready || row "cr-pg: rows" FAIL "PostgreSQL never answered after its restore"
if pg_sum >"$evidence/pg-after.txt" && cmp -s "$evidence/pg-before.txt" "$evidence/pg-after.txt"; then
    timing "cr-pg: running to first good read" $(($(now) - began))
    row "cr-pg: rows" PASS "$(cat "$evidence/pg-after.txt") (count and MD5 of every row, as written)"
else
    row "cr-pg: rows" FAIL "before $(cat "$evidence/pg-before.txt"), after $(tr '\n' ' ' <"$evidence/pg-after.txt")"
fi
if [[ $(pg "SELECT to_regclass('late') IS NULL") == t ]]; then
    row "cr-pg: the late table is gone" PASS "written after the newest archive"
else
    row "cr-pg: the late table is gone" FAIL "the table written after the newest archive is there"
fi
began=$(now)
if redis_sum >"$evidence/redis-after.txt" && cmp -s "$evidence/redis-before.txt" "$evidence/redis-after.txt"; then
    timing "cr-redis: running to first good read" $(($(now) - began))
    row "cr-redis: keys" PASS "$(cat "$evidence/redis-after.txt") (DBSIZE and MD5 of every value)"
else
    row "cr-redis: keys" FAIL "before $(cat "$evidence/redis-before.txt"), after $(tr '\n' ' ' <"$evidence/redis-after.txt")"
fi
if [[ $(x cr-redis -- redis-cli EXISTS late) == 0 ]]; then
    row "cr-redis: the late key is gone" PASS "written after the newest archive"
else
    row "cr-redis: the late key is gone" FAIL "the key written after the newest archive is there"
fi
rh_data "$data_read_ms" after
for app in "${apps[@]}"; do
    case $app in
        cr-files) [[ -s $evidence/files-after.tsv ]] || continue
            there=$(grep -c $'^./late.txt\t' "$evidence/files-after.tsv" || true) ;;
        cr-pg) there=$(pg "SELECT count(*) FROM pg_tables WHERE tablename = 'late'" || true) ;;
        cr-redis) there=$(x cr-redis -- redis-cli EXISTS late || true) ;;
    esac
    [[ $there != 0 && $there != 1 ]] || rh_late "$app" "$data_read_ms" "$there"
done
timing "from the power cut to the last app's data checked" $(($(now) - destroyed))

# --- 9. retire the dead nodes ---------------------------------------------------------
began=$(now)
for index in 2 3; do
    r decommission-node "${old_node[index]}" --workloads-stopped --reason "clean-machine restore drill: the machine is gone" \
        >"$evidence/decommission-$index.txt" 2>&1 ||
        row "decommission ${old_node[index]}" FAIL "$(tail -2 "$evidence/decommission-$index.txt" | tr '\n' ' ')"
done
timing "decommission the two dead nodes" $(($(now) - began))
r council status -o json >"$evidence/council-final.json" 2>&1 || true
r wtf >"$evidence/wtf-final.txt" 2>&1 || true
r volumes >"$evidence/volumes-final.txt" 2>&1 || true
row "after the restore" INFO "$(grep -m1 '^Summary:' "$evidence/wtf-final.txt" || echo 'wtf printed no summary'); council: $(python3 "$here/operations.py" council "$evidence/council-final.json" --voters 3 2>&1 | tr '\n' ' ')"
finish
