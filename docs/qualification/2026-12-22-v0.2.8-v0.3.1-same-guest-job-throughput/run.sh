#!/usr/bin/env bash
# #2209: is 0.3.1's slower job-throughput recording the guest or Reliaburger?
#
# Records the homepage job-throughput scenarios (scripts/demo/record-job-bench.py,
# the recorder every published recording used) for the published v0.2.8 and
# v0.3.1 on the SAME guest image, three runs each, alternating
# (0.2.8, 0.3.1, 0.2.8, 0.3.1, 0.2.8, 0.3.1), on a quiet Studio.
#
# Why not the quickstart: each release's quickstart boots only the guest image
# its own release key signed (0.2.8: Ubuntu 24.04 / Linux 6.8; 0.3.1: 26.04 /
# 7.0), so it can't put 0.2.8 on 0.3.1's guest. Instead this script makes two
# Lima VMs from one file, v0.3.1's published guest image
# (reliaburger-guest-ubuntu-26.04-20260927-aarch64.qcow2, checked against the
# release's SHA256SUMS and pinned by digest in the Lima template), at the
# homepage rig's 4 vCPU / 8 GiB, and builds a one-node cluster on each with
# that release's own `relish setup --ssh` (the path qualify-ssh-setup.sh
# qualifies). Each run then boots its VM, lets Bun settle, records, and stops
# the VM, so only one VM runs at a time and both get the same treatment.
#
# Inside each VM, as in the published recordings: the pinned BusyBox copied to
# /var/lib/reliaburger/cast/busybox, node.toml [process_workloads] naming it
# with mount_isolation = false, Bun's unit on --runtime mixed. The recorder
# (scripts/demo/, unchanged from v0.2.8 to today) comes from this checkout.
#
# Holds ~/.reliaburger/quiet.lock (tools/hold-quiet-lock.py) and writes
# rb-wt/QUIET for the whole run; a trap deletes the VMs, its own Lima home,
# the lock holder, the load sampler and the QUIET file it wrote.
#
#   2209-run.sh [--dry-run] [--record DIR] [--runs N] [--settle SECONDS] [--keep]
#
# --dry-run prints every step and touches nothing: no lock, no download, no VM.
set -euo pipefail

RB_WT=${RB_WT:-$HOME/github/rb-wt}
HERE=$(cd "$(dirname "$0")" && pwd)
CHECKOUT=${CHECKOUT:-$RB_WT/wt-gprep}
TOOLS=$RB_WT/tools
QUIET_FILE=$RB_WT/QUIET
QUIET_LOCK=$HOME/.reliaburger/quiet.lock
VERSIONS=(v0.2.8 v0.3.1)
GUEST_FROM=v0.3.1
GUEST_ASSET=reliaburger-guest-ubuntu-26.04-20260927-aarch64.qcow2
RELEASES=https://github.com/reliaburger/reliaburger/releases/download
BUSYBOX_SHA256=f19470457088612bc3285404783d9f93533d917e869050aca13a4139b937c0a5
# The published Linux binaries' digests, from the two releases' recording
# READMEs; setup --ssh must have installed exactly these.
expected_digest() {
    case $1 in
        v0.2.8/bun) echo 8a212344a4ccfc8fdefeff608ec3e74ce4f6bcbbe51bccda0da4a99a51c5568b ;;
        v0.2.8/relish) echo 546d297331cc895e0d11360cb001c8a8ae3b529e6dfed854767792b2828923ae ;;
        v0.3.1/bun) echo e857f9d1873c984ec4c0fa3ebece5a18837db33fd6e25ad0d7fbb9874cf8b5b2 ;;
        v0.3.1/relish) echo 7f9218249e5710b11ad875cb4908b016cb68240b1df2d3f149f5153845c4168c ;;
    esac
}

dry=no
keep=no
runs=3
settle=60
record=$RB_WT/scratch-2209/$(date -u +%Y-%m-%d)-v0.2.8-v0.3.1-same-guest-job-throughput
usage() { sed -n '2,30p' "$0" | sed 's/^# \{0,1\}//'; exit 2; }
while [[ $# -gt 0 ]]; do
    case $1 in
        --dry-run) dry=yes; shift ;;
        --keep) keep=yes; shift ;;
        --record) [[ $# -ge 2 ]] || usage; record=$2; shift 2 ;;
        --runs) [[ $# -ge 2 ]] || usage; runs=$2; shift 2 ;;
        --settle) [[ $# -ge 2 ]] || usage; settle=$2; shift 2 ;;
        -h|--help) usage ;;
        *) usage ;;
    esac
done
[[ $runs =~ ^[1-9]$ ]] || { echo "--runs takes 1 to 9" >&2; exit 2; }
[[ $settle =~ ^[0-9]+$ ]] || { echo "--settle takes whole seconds" >&2; exit 2; }

# Per run: VM boot ~1 min, settle, the recorder ~4 min (0.3.1's took 246 s),
# copy out and stop ~1 min. Once: downloads (~1.2 GB) and two setups ~20 min.
per_run=$((60 + settle + 250 + 60))
total_min=$(( (20 * 60 + 2 * runs * per_run) / 60 ))
echo "2209-run: ${#VERSIONS[@]} releases x $runs runs, alternating; estimated ${total_min} min wall clock (about $((per_run / 60)) min a run plus ~20 min setup)"
echo "record: $record"

step=0
say() { step=$((step + 1)); echo; echo "== step $step: $*"; }
# run CMD...: execute, or print in a dry run.
run() {
    if [[ $dry == yes ]]; then printf '   + %s\n' "$*"; else "$@"; fi
}
# run_sh 'SHELL TEXT': the same for a pipeline.
run_sh() {
    if [[ $dry == yes ]]; then printf '   + %s\n' "$1"; else bash -c "$1"; fi
}

work=
lock_pid=
sampler_pid=
wrote_quiet=no
vms=()
cleanup() {
    local status=$?
    set +e
    [[ -n $sampler_pid ]] && kill "$sampler_pid" 2>/dev/null
    if [[ -n $work && -d $work/lima ]]; then
        if [[ $keep == yes ]]; then
            echo "kept: VMs ${vms[*]} in LIMA_HOME=$work/lima" >&2
        else
            for vm in "${vms[@]}"; do LIMA_HOME=$work/lima limactl delete --force "$vm" >/dev/null 2>&1; done
            rm -rf "$work"
        fi
    fi
    [[ -n $lock_pid ]] && kill "$lock_pid" 2>/dev/null
    [[ $wrote_quiet == yes ]] && rm -f "$QUIET_FILE"
    if [[ $dry == yes ]]; then
        echo "2209-run: dry run, exit $status; nothing was started, so nothing to clean up" >&2
    else
        echo "2209-run: exit $status at $(date -u +%H:%M:%S); lock released, VMs $([[ $keep == yes ]] && echo kept || echo deleted)" >&2
    fi
    exit "$status"
}
trap cleanup EXIT
trap 'exit 130' INT TERM

# ---------------------------------------------------------------- preflight
say "preflight: tools, record directory, nothing else using the Studio"
for tool in limactl curl shasum python3; do command -v "$tool" >/dev/null || { echo "missing $tool" >&2; exit 1; }; done
[[ -f $CHECKOUT/scripts/demo/record-job-bench.py && -f $CHECKOUT/docs/website/install.sh ]] \
    || { echo "no reliaburger checkout at $CHECKOUT" >&2; exit 1; }
[[ ! -e $record ]] || { echo "$record exists; records are never overwritten" >&2; exit 1; }
[[ $(uname -m) == arm64 ]] || { echo "the guest image here is aarch64; run on Apple silicon" >&2; exit 1; }
echo "   disk free: $(df -h "$HOME" | awk 'NR == 2 {print $4}') (needs ~25 GiB)"
if [[ $dry == no ]]; then
    [[ ! -e $QUIET_FILE ]] || { echo "$QUIET_FILE exists: someone else holds the Studio quiet ($(cat "$QUIET_FILE"))" >&2; exit 1; }
    if ! python3 -I "$CHECKOUT/scripts/release/power_cut/quiet.py" check; then
        echo "a release gate holds the Studio; try later" >&2; exit 1
    fi
    if ps -axo command= | grep -E '(^|/)(cargo|cargo-nextest|rustc)( |$)' | grep -v grep >/dev/null; then
        echo "cargo or rustc is running; the recording needs a quiet Studio" >&2; exit 1
    fi
fi

say "take the quiet lock and write $QUIET_FILE"
if [[ $dry == yes ]]; then
    printf '   + python3 -I %s/hold-quiet-lock.py &   # HELD or BUSY\n' "$TOOLS"
    printf '   + echo "#2209 recording ..." > %s\n' "$QUIET_FILE"
else
    mkdir -p "$(dirname "$QUIET_LOCK")" "$record"
    python3 -I "$TOOLS/hold-quiet-lock.py" >"$record/quiet-lock.out" 2>&1 &
    lock_pid=$!
    for _ in 1 2 3 4 5 6 7 8 9 10; do grep -q . "$record/quiet-lock.out" && break; sleep 1; done
    if ! grep -q '^HELD' "$record/quiet-lock.out"; then
        lock_pid=
        echo "quiet lock busy: $(cat "$record/quiet-lock.out")" >&2; exit 1
    fi
    echo "#2209 job-throughput recording (2209-run.sh), from $(date -u +%FT%TZ); agents: no cargo, make or Lima" >"$QUIET_FILE"
    wrote_quiet=yes
fi

say "wait (up to 20 min) for power-cut runs to stand down and the 1-minute load to fall under 3"
if [[ $dry == no ]]; then
    deadline=$((SECONDS + 1200))
    until awk "BEGIN{exit !($(sysctl -n vm.loadavg | awk '{print $2}') < 3)}"; do
        (( SECONDS < deadline )) || { echo "load stayed at or above 3: $(sysctl -n vm.loadavg)" >&2; exit 1; }
        sleep 15
    done
    echo "   load $(sysctl -n vm.loadavg) at $(date -u +%H:%M:%S)"
else
    printf '   + poll sysctl vm.loadavg every 15 s until the 1-minute value < 3\n'
fi

# The rest lives in a short /tmp directory: Lima's socket paths are length-limited.
if [[ $dry == yes ]]; then work=/tmp/rb2209.DRYRUN; else work=$(mktemp -d /tmp/rb2209.XXXX); fi
export LIMA_HOME=$work/lima
mkdir_p() { run mkdir -p "$@"; }
mkdir_p "$work/bin" "$LIMA_HOME" "$record"

say "host load sampler (every 10 s) into $record/host-load.log"
if [[ $dry == no ]]; then
    ( while :; do echo "$(date -u +%H:%M:%S) $(sysctl -n vm.loadavg)"; sleep 10; done ) >"$record/host-load.log" &
    sampler_pid=$!
else
    printf '   + (while :; do date; sysctl -n vm.loadavg; sleep 10; done) > host-load.log &\n'
fi

# ---------------------------------------------------------------- downloads
say "install each release's macOS relish into its own RELIABURGER_HOME"
for version in "${VERSIONS[@]}"; do
    run_sh "RELIABURGER_HOME=$work/home-$version RELIABURGER_NO_MODIFY_PATH=1 RELIABURGER_VERSION=$version sh $CHECKOUT/docs/website/install.sh --install-only >$record/install-$version.log 2>&1"
    run_sh "$work/home-$version/bin/relish --version | tee -a $record/binaries.txt"
    run_sh "shasum -a 256 $work/home-$version/bin/relish | sed 's|$work/||' >> $record/binaries.txt"
done

say "download $GUEST_FROM's guest image and check it against the release's SHA256SUMS"
run curl -fsSL --retry 3 -o "$work/SHA256SUMS" "$RELEASES/$GUEST_FROM/SHA256SUMS"
run curl -fSL --retry 3 -o "$work/$GUEST_ASSET" "$RELEASES/$GUEST_FROM/$GUEST_ASSET"
if [[ $dry == no ]]; then
    want=$(awk -v f="$GUEST_ASSET" '$2 == f || $2 == "*"f {print $1}' "$work/SHA256SUMS")
    got=$(shasum -a 256 "$work/$GUEST_ASSET" | awk '{print $1}')
    [[ -n $want && $want == "$got" ]] || { echo "guest image digest $got doesn't match SHA256SUMS ($want)" >&2; exit 1; }
    echo "$GUEST_ASSET sha256 $got (matches $GUEST_FROM SHA256SUMS)" | tee -a "$record/binaries.txt"
else
    printf '   + compare shasum -a 256 %s with its SHA256SUMS line; stop on a mismatch\n' "$GUEST_ASSET"
    got=DIGEST
fi

# ---------------------------------------------------------------- VMs
say "write the Lima template: the one image, pinned by digest, 4 vCPU / 8 GiB / 20 GiB, user-v2 as qualify-ssh-setup.sh"
template="images:
  - location: \"$work/$GUEST_ASSET\"
    arch: \"aarch64\"
    digest: \"sha256:$got\"
cpus: 4
memory: \"8GiB\"
disk: \"20GiB\"
mounts: []
networks:
  - lima: user-v2"
if [[ $dry == yes ]]; then printf '%s\n' "$template" | sed 's/^/   | /'; else printf '%s\n' "$template" >"$work/vm.yaml"; cp "$work/vm.yaml" "$record/vm.yaml"; fi

# ssh with Lima's key and no host-key prompts, first on PATH for relish setup --ssh.
if [[ $dry == yes ]]; then
    printf '   + write %s/bin/ssh: /usr/bin/ssh with Lima'"'"'s key, no host-key checks\n' "$work"
else
    cat >"$work/bin/ssh" <<EOF
#!/bin/sh
exec /usr/bin/ssh -i "$LIMA_HOME/_config/user" -o IdentitiesOnly=yes \\
    -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o LogLevel=ERROR "\$@"
EOF
    chmod +x "$work/bin/ssh"
fi
export PATH=$work/bin:$PATH

vm_of() { echo "rb2209-${1//./}"; }
for version in "${VERSIONS[@]}"; do vms+=("$(vm_of "$version")"); done

# The environment every in-guest relish call gets: the admin token, the
# cluster CA, and the endpoint the prepare step found to answer.
GUEST_ENV='cd /root/cast && export RELIABURGER_TOKEN=$(cat admin.token) RELIABURGER_CA_CERT=/root/cast/root-ca.crt && if [ -s endpoint ]; then export RELIABURGER_ENDPOINT=$(cat endpoint); fi;'
# gsh VM CMD: a root shell command in the guest.
gsh() { local vm=$1; shift; run limactl shell "$vm" sudo bash -c "$*"; }

say "create and start both VMs, and record what the guest is"
for vm in "${vms[@]}"; do
    run_sh "limactl create --name $vm --tty=false $work/vm.yaml >$record/lima-create-$vm.log 2>&1"
    run_sh "limactl start $vm >$record/lima-start-$vm.log 2>&1"
    # 24.04 guests on this Studio sometimes booted with systemd-logind spinning
    # (qualify-ssh-setup.sh); replace it if so, and say so in the record.
    gsh "$vm" 'p=$(pidof systemd-logind) || exit 0; a=$(awk "{print \$14+\$15}" /proc/$p/stat); sleep 2; b=$(awk "{print \$14+\$15}" /proc/$p/stat); if [ $((b - a)) -gt 150 ]; then kill -9 $p; sleep 2; systemctl start systemd-logind; echo logind-replaced; fi'
    run_sh "limactl shell $vm bash -c 'uname -a; cat /etc/os-release; nproc; free -m; cat /usr/share/reliaburger/guest-image.json' >$record/guest-$vm.txt 2>&1"
done

say "build a one-node cluster on each VM with that release's own relish setup --ssh"
for version in "${VERSIONS[@]}"; do
    vm=$(vm_of "$version")
    if [[ $dry == yes ]]; then port=SSH_PORT; address=GUEST_ADDRESS; else
        port=$(limactl list --format '{{.SSHLocalPort}}' "$vm")
        address=$(ssh -p "$port" "$USER@127.0.0.1" "ip -4 -o addr show scope global | awk 'NR == 1 { split(\$4, a, \"/\"); print a[1] }'")
    fi
    run_sh "RELIABURGER_HOME=$work/home-$version $work/home-$version/bin/relish setup --ssh $USER@127.0.0.1:$port --advertise $address >$record/setup-$version.log 2>&1"
    # Bun's and relish's digests in the guest must be the published ones.
    for binary in bun relish; do
        if [[ $dry == yes ]]; then
            printf '   + check sha256 of /usr/local/bin/%s in %s is %s\n' "$binary" "$vm" "$(expected_digest "$version/$binary")"
        else
            digest=$(limactl shell "$vm" sha256sum /usr/local/bin/$binary | awk '{print $1}')
            [[ $digest == "$(expected_digest "$version/$binary")" ]] \
                || { echo "$vm: /usr/local/bin/$binary is $digest, not the published $version" >&2; exit 1; }
            echo "$version guest $binary sha256 $digest (published)" >>"$record/binaries.txt"
        fi
    done
done

say "prepare each VM as the published recordings did: BusyBox, process workloads, --runtime mixed, the recorder"
run_sh "tar -C $CHECKOUT -czf $work/demo.tgz scripts/demo"
for version in "${VERSIONS[@]}"; do
    vm=$(vm_of "$version")
    home=$work/home-$version
    # The admin token and the cluster's root CA from the saved context.
    run_sh "python3 -I -c 'import json,sys; c=json.load(open(sys.argv[1])); open(sys.argv[2],\"w\").write(c[\"token\"].strip()); print(c[\"ca_cert\"])' $home/context.json $work/$version.token > $work/$version.ca-path"
    run_sh "limactl shell $vm sudo install -d -m 700 /root/cast /var/lib/reliaburger/cast"
    run_sh "limactl shell $vm sudo tee /root/cast/admin.token < $work/$version.token >/dev/null"
    run_sh "limactl shell $vm sudo tee /root/cast/root-ca.crt < \$(cat $work/$version.ca-path) >/dev/null"
    run_sh "limactl shell $vm sudo tar -C /root/cast -xzf - < $work/demo.tgz"
    # A one-second baseline unpacks the pinned image into root's cache; copy
    # its BusyBox and check it is the byte-identical one every recording used.
    # The quickstart recordings used relish's default endpoint; a cluster
    # setup --ssh built may only answer on its advertised address. Keep the
    # first that answers (empty = the default).
    gsh "$vm" "cd /root/cast && : > endpoint && for e in '' https://127.0.0.1:9117 https://\$(ip -4 -o addr show scope global | awk 'NR == 1 { split(\$4, a, \"/\"); print a[1] }'):9117; do printf %s \"\$e\" > endpoint; ( $GUEST_ENV relish status >/dev/null 2>&1 ) && exit 0; done; echo 'relish in the guest reaches no API endpoint' >&2; exit 1"
    run_sh "limactl shell $vm sudo cat /root/cast/endpoint > $record/endpoint-$version.txt"
    gsh "$vm" "$GUEST_ENV relish bench --scenario jobs-vm-baseline --seconds 1 >/root/cast/prep-bench.log 2>&1; b=\$(find /root/.cache/reliaburger/bench-jobs/images -path '*/bin/busybox' -type f | head -1); install -m 755 \"\$b\" /var/lib/reliaburger/cast/busybox; sha256sum /var/lib/reliaburger/cast/busybox | grep -q $BUSYBOX_SHA256"
    # setup --ssh may already write a [process_workloads] table; set the two
    # keys inside it (or add the table) without touching the rest.
    run_sh "limactl shell $vm sudo tee /root/cast/set_process_workloads.py < $HERE/set_process_workloads.py >/dev/null"
    gsh "$vm" "python3 -I /root/cast/set_process_workloads.py /etc/reliaburger/node.toml"
    gsh "$vm" "unit=\$(systemctl show -p FragmentPath --value reliaburger); sed -i 's/--runtime runc/--runtime mixed/' \"\$unit\"; grep -q -- '--runtime mixed' \"\$unit\"; systemctl daemon-reload; systemctl restart reliaburger"
    run_sh "limactl shell $vm sudo cat /etc/reliaburger/node.toml > $record/node-$version.toml"
    run limactl stop "$vm"
done

# ---------------------------------------------------------------- runs
# The hello app's ingress host is the setup target's host (127.0.0.1 here);
# try that, then the guest's own address.
record_run() {
    local index=$1 version=$2 vm out
    vm=$(vm_of "$version")
    out=$record/run-$index-$version
    say "run $index of $((runs * ${#VERSIONS[@]})): $version on $vm"
    run mkdir -p "$out"
    run_sh "limactl start $vm >$out/lima-start.log 2>&1"
    gsh "$vm" "for i in \$(seq 1 120); do systemctl is-active -q reliaburger && pgrep -f 'httpd -f -p 8080' >/dev/null && break; sleep 2; done; systemctl is-active -q reliaburger"
    run sleep "$settle"
    local url=SERVICE_URL bun=BUN_PID httpd=HTTPD_PID
    if [[ $dry == no ]]; then
        url=
        for candidate in http://127.0.0.1/ "http://$(limactl shell "$vm" sh -c "ip -4 -o addr show scope global | awk 'NR == 1 { split(\$4, a, \"/\"); print a[1] }'")/"; do
            if grep -q 'Reliaburger is running' <<<"$(limactl shell "$vm" curl -fsS -m 5 "$candidate" 2>/dev/null)"; then url=$candidate; break; fi
        done
        [[ -n $url ]] || { echo "$vm: hello doesn't answer through the ingress" >&2; exit 1; }
        bun=$(limactl shell "$vm" sudo systemctl show -p MainPID --value reliaburger)
        httpd=$(limactl shell "$vm" pgrep -f 'httpd -f -p 8080' | head -1)
    else
        printf '   + find the service URL: http://127.0.0.1/ or http://GUEST_ADDRESS/ answering "Reliaburger is running"\n'
    fi
    run_sh "echo \"start \$(date -u +%FT%TZ) load \$(sysctl -n vm.loadavg) bun $bun httpd $httpd url $url\" > $out/run.txt"
    gsh "$vm" "$GUEST_ENV rm -rf rec && python3 -I scripts/demo/record-job-bench.py --host-binary /var/lib/reliaburger/cast/busybox --service-url $url --observe-pid $bun --observe-pid $httpd --observe-dir /var/lib/reliaburger/data --output /root/cast/rec > /root/cast/record.log 2>&1; s=\$?; tar -C /root/cast -czf /root/cast/rec.tgz rec record.log; exit \$s" || echo "   run $index: the recorder failed; its output is kept" >&2
    run_sh "echo \"end \$(date -u +%FT%TZ) load \$(sysctl -n vm.loadavg)\" >> $out/run.txt"
    run_sh "limactl shell $vm sudo cat /root/cast/rec.tgz | tar -C $out -xzf -"
    run_sh "limactl shell $vm sudo journalctl -u reliaburger --since '-15 min' --no-pager > $out/bun-journal.log 2>&1 || true"
    run limactl stop "$vm"
}

index=0
for _ in $(seq 1 "$runs"); do
    for version in "${VERSIONS[@]}"; do
        index=$((index + 1))
        record_run "$index" "$version"
    done
done

# ---------------------------------------------------------------- summary
say "summarise every run's rates into $record/summary.md"
summary='import json, pathlib, statistics, sys
record = pathlib.Path(sys.argv[1])
names = {"jobs-vm-baseline": "VM baseline", "jobs-containers": "Fresh containers", "jobs-shared-containers": "Shared containers", "jobs-host-processes": "Host jobs"}
rates = {}
lines = ["| Run | Release | " + " | ".join(names.values()) + " |", "|---|---|" + "---:|" * len(names)]
for run in sorted(record.glob("run-*"), key=lambda p: int(p.name.split("-")[1])):
    version = run.name.split("-", 2)[2]
    report = run / "rec" / "report.json"
    if not report.exists():
        lines.append(f"| {run.name} | {version} | no report |"); continue
    data = json.loads(report.read_text())
    rows = {data["baseline"]["scenario"]: data["baseline"]["successes_per_second"]}
    rows.update({t["scenario"]: t["successes_per_second"] for t in data["tiers"]})
    for scenario, rate in rows.items(): rates.setdefault((version, scenario), []).append(rate)
    lines.append(f"| {run.name.split(chr(45))[1]} | {version} | " + " | ".join(f"{rows.get(s, 0):,.1f}/s" for s in names) + " |")
lines += ["", "| Release | " + " | ".join(f"{n} (median)" for n in names.values()) + " |", "|---|" + "---:|" * len(names)]
for version in sorted({v for v, _ in rates}):
    lines.append(f"| {version} | " + " | ".join(f"{statistics.median(rates.get((version, s), [0])):,.1f}/s" for s in names) + " |")
(record / "summary.md").write_text("\n".join(lines) + "\n")
print("\n".join(lines))'
if [[ $dry == yes ]]; then
    printf '   + python3 -I -c SUMMARY %s   # per-run table and per-release medians\n' "$record"
else
    python3 -I -c "$summary" "$record"
fi

say "clean up (the trap): delete both VMs and $work, release the quiet lock, remove $QUIET_FILE"
echo
echo "done. Copy $record into docs/qualification/ with a README (rig, digests, the"
echo "table, what the guest explains) and update #2209 and the recordings' captions."
