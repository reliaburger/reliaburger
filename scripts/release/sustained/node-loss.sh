# shellcheck shell=bash
# shellcheck disable=SC2154  # evidence, repository, vm, down, address and the helpers are qualify-sustained.sh's
# What the soak's 0.4.2 lanes share (the 0.4.2 plan's group 8): the standby
# (#2114), failover (#2114), rehearsal (#632) and resilience (#631) features
# source this file from their own hooks. Sourcing it defines functions and
# settings and does nothing else. scripts/release/node_loss.py is its Python
# side, and says what the write ledger is.
#
# Standby copies and snapshots need the volumes directory on Btrfs, and the
# quickstart's guests keep it on ext4. node_loss_btrfs gives nodes 1 and 3 a
# Btrfs filesystem in a loop file, mounted at boot before Bun starts, and
# points `[storage] volumes` at it: soak-standby lives on those two nodes
# (the node label soak-standby), soak-vault on node 1, and the soak's Redis on
# node 3 moves with them. Node 2 keeps ext4, so soak-writer's loop volume
# stays covered.

NODE_LOSS_MOUNT=/var/lib/reliaburger/btrfs-volumes
NODE_LOSS_IMAGE=/var/lib/reliaburger-btrfs-volumes.img
NODE_LOSS_IMAGE_SIZE=4G
NODE_LOSS_BTRFS_NODES='1 3'

node_loss_helper() { python3 "$repository/scripts/release/node_loss.py" "$@"; }

# node_loss_cycle INDEX: whether cycle INDEX loses a node (the failover
# lane's slot, or the resilience lane's without it): every odd cycle of the
# full schedule, and cycles 1, 5, ... of the compressed one, whose ten-minute
# cycles can't fit a slot of up to half an hour every other time
# (node_loss.losses_owed).
node_loss_cycle() {
    if [ "${schedule:-full}" = compressed ]; then
        [ $(( $1 % 4 )) -eq 1 ]
    else
        [ $(( $1 % 2 )) -eq 1 ]
    fi
}

# node_loss_active NAME: whether this run has the feature NAME (not skipped
# or dropped).
node_loss_active() { [[ " ${soak_features[*]-} " == *" $1 "* ]]; }

# node_loss_btrfs NODE: in a configure hook, put NODE's volumes on Btrfs
# (nodes 1 and 3 only; others are left alone). Idempotent: the standby and
# rehearsal features both ask.
node_loss_btrfs() {
    local node=$1
    [[ " $NODE_LOSS_BTRFS_NODES " == *" $node "* ]] || return 0
    gsh_in "$node" "$NODE_LOSS_IMAGE" "$NODE_LOSS_MOUNT" "$NODE_LOSS_IMAGE_SIZE" <<'GUEST' || return 1
set -e
image=$1 mount=$2 size=$3
command -v mkfs.btrfs > /dev/null
# Mounted at every boot before Bun starts, and Bun won't start without it;
# after the root is writable, or the loop device comes up read-only. An
# entry an older harness wrote is replaced, mounted or not.
fstab=${FSTAB:-/etc/fstab}; entry="$image $mount btrfs loop,x-systemd.after=systemd-remount-fs.service,x-systemd.before=reliaburger.service,x-systemd.required-by=reliaburger.service 0 0"; kept=$(grep -v " $mount btrfs " "$fstab" || true); printf '%s\n%s\n' "$kept" "$entry" > "$fstab.new" && mv "$fstab.new" "$fstab" # fstab-entry
systemctl daemon-reload
if ! findmnt -n -t btrfs "$mount" > /dev/null; then
    [ -f "$image" ] || { truncate -s "$size" "$image"; mkfs.btrfs -q "$image"; }
    mkdir -p "$mount"
    mount "$mount"
fi
findmnt -n -t btrfs "$mount" > /dev/null
GUEST
    case " ${settings[*]-} " in *" storage.volumes=\"$NODE_LOSS_MOUNT\" "*) ;; *) settings+=("storage.volumes=\"$NODE_LOSS_MOUNT\"") ;; esac
    if [ -z "${node_loss_btrfs_noted:-}" ]; then
        node_loss_btrfs_noted=1
        meta deviations+ "nodes $NODE_LOSS_BTRFS_NODES keep their managed volumes on Btrfs (a $NODE_LOSS_IMAGE_SIZE loop file at $NODE_LOSS_IMAGE, mounted at $NODE_LOSS_MOUNT before Bun starts; node.toml \`[storage] volumes\`), for standby copies and snapshots (the 0.4.2 lanes); node 2 keeps ext4"
    fi
}

# The standby lane's app, which the failover lane powers off under it: a
# ledger line a second (node_loss.py), on a managed volume, on a node
# labelled soak-standby, copied to the other one at least every minute.
node_loss_standby_manifest() {
    cat <<'TOML'
[app.soak-standby]
image = "public.ecr.aws/docker/library/busybox@sha256:9532d8c39891ca2ecde4d30d7710e01fb739c87a8b9299685c63704296b16028"
memory = "1Mi-16Mi"
command = ["/bin/sh", "-c", '''
trap 'exit 0' TERM
f=/data/ledger
touch "$f"
awk 'NF == 4 && length($4) == 10' "$f" > "$f.tmp" && mv "$f.tmp" "$f" && sync
boot=$(cat /proc/sys/kernel/random/boot_id)
run=$(head -c 6 /dev/urandom | od -An -tx1 | tr -d ' \n')
n=$(tail -n 1 "$f" | cut -d ' ' -f 1)
n=${n:-0}
echo "RESUME $n boot $boot run $run"
while true; do
  n=$((n + 1))
  echo "$n $boot $run $(date +%s)" >> "$f"
  sync
  echo "ACK $n"
  sleep 1
done
''']

[[app.soak-standby.volumes]]
path = "/data"
size = "128Mi"

[app.soak-standby.placement]
required = ["soak-standby=yes"]

[app.soak-standby.standby]
max_loss = "2m"
TOML
}

# node_loss_node_of APP [NODE_NAME]...: the index of the node APP serves on,
# not counting the nodes named, or nothing.
node_loss_node_of() {
    local found
    found=$(instances_json 2> /dev/null | node_loss_helper instance "$@") || return 1
    node_index "${found%% *}"
}

# node_loss_ledger_summary NODE: LEDGER_SUMMARY of soak-standby's ledger,
# through NODE's own instance.
node_loss_ledger_summary() {
    node_exec "$1" soak-standby default "awk '$(node_loss_helper summary-awk)' /data/ledger"
}

# node_loss_ledger_tail NODE: the ledger's last whole line, as `SEQ T`.
node_loss_ledger_tail() {
    node_exec "$1" soak-standby default "awk 'NF == 4 { seq = \$1; t = \$4 } END { print seq, t }' /data/ledger"
}

# node_loss_tombstones NODE: `@@ PATH` and the summary of every copy of
# soak-standby's volume NODE kept aside (`*.move-tombstone-*`). The awk
# program travels inside the script, not as an argument: `limactl shell`
# joins its arguments into one command line.
node_loss_tombstones() {
    {
        printf 'root=%q\n' "$NODE_LOSS_MOUNT/default/soak-standby"
        printf "program=\$(cat <<'NODE_LOSS_AWK'\n%s\nNODE_LOSS_AWK\n)\n" "$(node_loss_helper summary-awk)"
        cat <<'GUEST'
[ -d "$root" ] || exit 0
find "$root" -maxdepth 3 -path '*move-tombstone*' -name ledger 2> /dev/null | sort | while read -r file; do
    echo "@@ $file"
    awk "$program" "$file"
done
GUEST
    } | gsh_in "$1"
}

node_loss_boot() { gsh "$1" 'cat /proc/sys/kernel/random/boot_id' 2> /dev/null; }

# node_loss_standby_json FILE: soak-standby's `standby` evidence, one JSON
# line (null when the app has none), from the first node that answers.
node_loss_standby_json() {
    local node file=$1
    for node in 1 2 3; do
        [ "${down[node]:-0}" = 0 ] || continue
        api_get "$node" /v1/diagnostics/apps > "$file" 2> /dev/null && { node_loss_helper standby "$file"; return 0; }
    done
    echo null
}

# --- the resilience lane's bookkeeping around a node loss --------------------
# node_loss_begin NODE MAKER, node_loss_sample NODE and node_loss_end NODE do
# nothing unless the resilience lane runs.

node_loss_begin() {
    local node=$1 maker=$2 directory
    node_loss_active resilience || return 0
    directory=$evidence/resilience/loss-$(date +%s)
    mkdir -p "$directory" || return 1
    node_loss_dir=$directory
    echo "$maker" > "$directory/maker"
    date +%s > "$directory/started"
    if ! api_get "$(api_node)" /v1/resilience > "$directory/prediction.json" 2> "$directory/prediction.err"; then
        rm -f "$directory/prediction.json"
    fi
    # Every node's instances, the one about to go among them: the counts the
    # app should be back at once it's replaced.
    instances_json 2> /dev/null | node_loss_helper ready > "$directory/before.json"
}

node_loss_sample() {
    local node=$1 leader=false
    [ -n "${node_loss_dir:-}" ] || return 0
    if rel --output json nodes > "$node_loss_dir/.nodes.json" 2> /dev/null \
        && [ -n "$(check nodes-json "$node_loss_dir/.nodes.json" leader 2> /dev/null | head -n 1)" ]; then
        leader=true
    fi
    printf '{"t": %s, "leader": %s, "ready": %s}\n' "$(date +%s)" "$leader" \
        "$(instances_json 2> /dev/null | node_loss_helper ready --exclude "${vm[node]}")" >> "$node_loss_dir/samples.jsonl"
}

node_loss_end() {
    local node=$1 directory=${node_loss_dir:-}
    [ -n "$directory" ] || return 0
    node_loss_dir=
    mkdir -p "$evidence/resilience"
    python3 - "$directory" "${vm[node]}" >> "$evidence/resilience/losses.jsonl" <<'PY' || return 1
import json, sys, time
from pathlib import Path
directory, node = Path(sys.argv[1]), sys.argv[2]

def load(name, default=None):
    try:
        return json.loads((directory / name).read_text())
    except (OSError, ValueError):
        return default

samples = []
for line in (directory / "samples.jsonl").read_text().splitlines() if (directory / "samples.jsonl").exists() else ():
    try:
        samples.append(json.loads(line))
    except ValueError:
        pass
error = (directory / "prediction.err").read_text().strip() if (directory / "prediction.err").exists() else ""
print(json.dumps({"t": int((directory / "started").read_text()), "node": node,
                  "maker": (directory / "maker").read_text().strip(), "prediction": load("prediction.json"),
                  "error": error or None, "before": load("before.json", {}), "samples": samples,
                  "ended": int(time.time())}, sort_keys=True))
PY
    feature_done resilience loss "${vm[node]} lost for $(( $(date +%s) - $(cat "$directory/started") )) s"
}
