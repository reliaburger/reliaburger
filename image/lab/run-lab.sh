#!/usr/bin/env bash
# The release gate's hardware lane (#2656): reinstall the lab's machines on
# a lab build, claim them, and run every hardware check, then write the
# qualification record. image/lab/README.md, "The hardware lane", walks
# through a run.
#
#   run-lab.sh <lab-dir> plan                 what would run, and who does it
#   run-lab.sh <lab-dir> <step|all> [step...] run steps, in the lane's order
#
# lab.toml (LAB_CONFIG, by default image/lab/lab.toml) names the machines,
# the router and the plugs; lab.example.toml shows every key. Nothing runs
# without a valid one.
#
# <lab-dir> holds relish, art/ (appliance-x86_64), next/
# (appliance-x86_64-next) and results/. The fetch step fills it, given
# RUN=<appliance run id>. Each finished step leaves results/.done-<step>, so
# `all` resumes where it stopped; delete the marker to run a step again.
# Steps always run in the order of ALL below, whatever order they're named
# in. A step that couldn't run stops the lane and leaves no marker; a check
# that ran and failed is a `fail` line in results/verdicts.tsv, and the lane
# goes on.
#
# The first three machines have fixed roles: the first takes the ten
# reboots, the power pull, the network cut and out of tries; the second the
# cable pull, the network-first boot and the SIGKILL drill; the third the
# broken update.
#
# Where lab.toml names a plug, a router link-down or a Mac that routes the
# lab, the power pull, the cable pull and the network cut run by
# themselves; otherwise they ask a person, as the run sheet always did.
# Starting and stopping netboot (it needs sudo in a terminal of its own) and
# the console check (#2150, optional) always ask. LAB_UNATTENDED=1 makes
# every question a failure instead of a wait, except the console check,
# which it records as not checked.
#
# Only the install step wipes, and only after LAB_CONFIRM_WIPE=<lab name> or
# the typed answer `wipe <lab name>`; it refuses once .installed exists.
set -uo pipefail

usage="usage: run-lab.sh <lab-dir> plan | <step|all> [step...]"
HERE=$(cd "$(dirname "$0")" && pwd)
HW=$HERE/hardware
REPO=$(cd "$HERE/../.." && pwd)
PY=${LAB_PYTHON:-python3}
CONFIG=${LAB_CONFIG:-$HERE/lab.toml}

ALL=(stopsoak netboot install claim console chaos fallback cable update bootorder netbootoff reboots drills power pf failover soak record)
KNOWN=(fetch "${ALL[@]}")

[ $# -ge 2 ] || { echo "$usage" >&2; exit 2; }
conf=$("$PY" -I "$HW/labconf.py" shell "$CONFIG") || {
    echo "run-lab.sh: no usable lab config at $CONFIG (copy image/lab/lab.example.toml, or set LAB_CONFIG)" >&2
    exit 2
}
eval "$conf"

mkdir -p "$1/results" || exit 1
D=$(cd "$1" && pwd) || exit 1
shift
cd "$D" || exit 1
for v in $(env | sed -n 's/^\(RELIABURGER_[A-Z_]*\)=.*/\1/p'); do unset "$v"; done

CH=http://$LAB_ROUTER:$LAB_CHANNEL_PORT/releases/download/os-channel/os-channel.json
NB=results/01-netboot.log
L=results/00-laptop.log
STEP=""
GAPS=$REPO/image/tests/failover_gaps.py
CUT_ANCHOR=com.apple/reliaburger-cut

# --- helpers -----------------------------------------------------------------

S(){ local ip=$1; shift; ssh -o ConnectTimeout=5 -o BatchMode=yes -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o LogLevel=ERROR "root@$ip" "$@"; }
log(){ echo "### $(date -u +%FT%TZ) [laptop] $*" | tee -a "$L"; }
line(){ sed -n "${1}p" <<<"$2"; }
# verdict pass|fail|skip|note <text>: one line of the record.
verdict(){ printf '%s\t%s\t%s\t%s\n' "$(date -u +%FT%TZ)" "$STEP" "$1" "$2" >> results/verdicts.tsv; log "$STEP $1: $2"; }
# ask "<what to do>": waits for Enter and records the answer in ANSWER.
ask(){
    if [ -n "${LAB_UNATTENDED:-}" ]; then log "needs a person, and LAB_UNATTENDED is set: $*"; return 1; fi
    echo; echo ">>> YOUR TURN: $*"
    ANSWER=""
    read -r -p ">>> Press Enter when done (or type a note, then Enter): " ANSWER || { log "no answer: $*"; return 1; }
    echo "### $(date -u +%FT%TZ) [person] $* -- note: ${ANSWER:-done}" >> "$L"
}
ver(){ local listing; listing=$(ls "$1" 2>/dev/null); grep -o 'reliaburger-os_[0-9.]*\.efi' <<<"$listing" | head -1 | sed 's/reliaburger-os_//; s/\.efi//'; }
next_versions(){ ls next/releases/download 2>/dev/null | sed -n 's/^os-\([0-9.]*\)-x86_64$/\1/p' | sort -V; }
# After the update step the units run the next version; later runs read it here.
OS_NOW=${OS_NOW:-$(cat results/.os-now 2>/dev/null || ver art/x86_64)}
OS_NEXT=${OS_NEXT:-$(next_versions | head -1)}
OS_BROKEN=${OS_BROKEN:-$(next_versions | tail -1)}
os_url(){ echo "http://$LAB_ROUTER:$LAB_CHANNEL_PORT/releases/download/os-$1-x86_64"; }
now_ms(){ "$PY" -c 'import time; print(int(time.time() * 1000))'; }

# os_version <ip>: the OS a unit runs, or nothing.
os_version(){ local out; out=$(S "$1" "sed -n 's/^IMAGE_VERSION=//p' /etc/os-release" 2>/dev/null); tr -d '"' <<<"$out"; }
# wait_bun <ip> <timeout s> [version]: Bun active (on that OS); prints the seconds it took.
wait_bun(){
    local t0 out state version
    t0=$(date +%s)
    while :; do
        out=$(S "$1" "systemctl is-active reliaburger; sed -n 's/^IMAGE_VERSION=//p' /etc/os-release" 2>/dev/null)
        state=$(line 1 "$out"); version=$(line 2 "$out" | tr -d '"')
        if [ "$state" = active ] && { [ -z "${3:-}" ] || [ "$version" = "$3" ]; }; then echo $(( $(date +%s) - t0 )); return 0; fi
        [ $(( $(date +%s) - t0 )) -gt "$2" ] && return 1
        sleep 5
    done
}
# wait_listed <mac> <timeout s>: a fresh install answers `relish machines`
# (SSH stays off until the claim, so it's the only way to see one).
wait_listed(){
    local t0 out
    t0=$(date +%s)
    while :; do
        out=$(./relish machines -o json 2>/dev/null) && grep -qi "\"$1\"" <<<"$out" && { echo $(( $(date +%s) - t0 )); return 0; }
        [ $(( $(date +%s) - t0 )) -gt "$2" ] && return 1
        sleep 15
    done
}
# alive <name>: `relish nodes` shows the node alive.
alive(){ local out; out=$(./relish nodes 2>/dev/null); grep -qE "^$1 .* alive( |$)" <<<"$out"; }
alive_count(){ local out; out=$(./relish nodes 2>/dev/null); grep -c ' alive' <<<"$out"; }
nginx_line(){ local out; out=$(./relish apps 2>&1); awk '$2=="nginx"{print $3,$4,$5,$6}' <<<"$out"; }

# Boot logs are matched from a line mark taken before the action, never by time.
nb_mark(){ if [ -e "$NB" ]; then wc -l < "$NB" | tr -d ' '; else echo 0; fi; }
nb_since(){ [ -e "$NB" ] || return 0; tail -n +$(( $1 + 1 )) "$NB" | grep -E "log ($2|$3)[: ]"; } # nb_since <mark> <mac> <ip>
nb_any_since(){ [ -e "$NB" ] || return 0; tail -n +$(( $1 + 1 )) "$NB"; }
# wait_serving <mark> <start pattern> <timeout s>: a netboot started after the mark and is serving.
wait_serving(){
    local t0 out
    t0=$(date +%s)
    while :; do
        out=$(nb_any_since "$1")
        if grep -qF "$2" <<<"$out" && grep -qiE "serving|listening|dhcp" <<<"$out"; then return 0; fi
        [ $(( $(date +%s) - t0 )) -gt "$3" ] && return 1
        sleep 2
    done
}

# power <plug> on|off|state: the plug, through power.py and the keys file.
power(){ "$PY" -I "${LAB_POWER_SCRIPT:-$HW/power.py}" --config "$LAB_PLUG_KEYS" "$@"; }
cable_automated(){ [ -n "${CABLE_PLUGS[$1]}${CABLE_DOWN[$1]}" ]; }
cable_out(){
    if [ -n "${CABLE_PLUGS[$1]}" ]; then power "${CABLE_PLUGS[$1]}" off; else bash -c "${CABLE_DOWN[$1]}"; fi || return 1
    CABLE_OUT=$1
}
cable_in(){
    if [ -n "${CABLE_PLUGS[$1]}" ]; then power "${CABLE_PLUGS[$1]}" on; else bash -c "${CABLE_UP[$1]}"; fi || return 1
    CABLE_OUT=""
}
power_off(){ power "$1" off || return 1; POWERED_OFF=$1; }
power_on(){ power "$1" on || return 1; POWERED_OFF=""; }

# pf_cut <ip> <name>: drop the unit's traffic at the Mac, in an anchor of
# its own under com.apple/* (which macOS's pf.conf evaluates), so the lab's
# NAT anchor stays as it is. pfctl -E takes a reference on pf; pf_restore
# hands it back with -X, so pf stays on only if something else wants it.
pf_cut(){
    local conf=results/pf-$2.conf out
    printf 'block drop quick on %s from %s to any\nblock drop quick on %s from any to %s\n' \
        "$LAB_INTERFACE" "$1" "$LAB_INTERFACE" "$1" > "$conf"
    PF_CUT=1
    sudo pfctl -a "$CUT_ANCHOR" -f "$conf" || return 1
    out=$(sudo pfctl -E 2>&1) || { echo "$out"; return 1; }
    PF_TOKEN=$(sed -n 's/^Token : *//p' <<<"$out")
}
pf_restore(){
    local rc=0
    sudo pfctl -a "$CUT_ANCHOR" -F rules || rc=1
    [ -n "${PF_TOKEN:-}" ] && { sudo pfctl -X "$PF_TOKEN" || rc=1; }
    PF_CUT=""; PF_TOKEN=""
    return $rc
}

# A lane stopped half way (Ctrl-C, a failed command) never leaves a unit
# cut off, unplugged or powered off.
PF_CUT=""; PF_TOKEN=""; CABLE_OUT=""; POWERED_OFF=""; PROBER=""
restore_all(){
    [ -n "$PROBER" ] && kill "$PROBER" 2>/dev/null
    [ -n "$PF_CUT" ] && { echo "restoring: the network cut"; pf_restore; }
    [ -n "$CABLE_OUT" ] && { echo "restoring: ${NAMES[$CABLE_OUT]}'s cable"; cable_in "$CABLE_OUT"; }
    [ -n "$POWERED_OFF" ] && { echo "restoring: plug $POWERED_OFF"; power_on "$POWERED_OFF"; }
    PROBER=""
}
trap restore_all EXIT
trap 'exit 130' INT TERM

# netboot_script <file> wipe|no-wipe: the script a person runs, with sudo,
# in a terminal of its own. Only step_install asks for `wipe`.
netboot_script(){
    local file=$1 mode=$2 note="no --reinstall, no --wipe" flags="" m guard=""
    if [ "$mode" = wipe ]; then
        note="INSTALL: --reinstall --wipe"
        flags=" --reinstall"
        for m in "${MACS[@]}"; do flags="$flags --wipe $m"; done
        guard="if [ -e .installed ]; then echo \"refusing: .installed exists (units already installed); run ./start-netboot.sh instead\"; exit 1; fi"
    fi
    for m in "${MACS[@]}"; do flags="$flags --mac $m"; done
    cat > "$file" <<EOF
#!/usr/bin/env bash
# Written by run-lab.sh ($mode). $([ "$mode" = wipe ] && echo "INSTALL ONLY: wipes and reinstalls every machine. Never restart it; use start-netboot.sh." || echo "Serves netboot without reinstalling or wiping. Safe to restart.")
for v in \$(env | sed -n 's/^\(RELIABURGER_[A-Z_]*\)=.*/\1/p'); do unset "\$v"; done
cd '$D' || exit 1
$guard
echo "### \$(date -u +%FT%TZ) [person] netboot started ($note)" >> $NB
caffeinate -i sudo ./relish netboot art --key art/x86_64/spike-signing-key.pub.pem --interface $LAB_INTERFACE --for 8h --mode-dhcp-proxy --stream-logs=units$flags 2>&1 | tee -a $NB
EOF
    chmod +x "$file"
    bash -n "$file"
}

# --- steps -------------------------------------------------------------------

step_fetch(){ L=results/00-laptop.log
    : "${RUN:?set RUN=<appliance run id>}"
    local repo=${LAB_REPO:-reliaburger/reliaburger} n sha t
    log "fetch appliance run $RUN"
    for n in appliance-x86_64:art/x86_64 appliance-x86_64-next:next; do
        for t in 1 2 3; do rm -rf "${n#*:}"; gh run download "$RUN" -R "$repo" -n "${n%%:*}" -D "${n#*:}" && break; echo retry; done
    done
    sha=$(gh run view "$RUN" -R "$repo" --json headSha -q .headSha) || return 1
    if [ -n "${REL:-}" ]; then
        # An image built with bun_release=<staged release> takes relish from that release too.
        log "build commit $sha; relish from staged release $REL"
        gh release download "$REL" -R "$repo" -p relish-macos-aarch64 -p SHA256SUMS --clobber || return 1
        local sums; sums=$(grep ' relish-macos-aarch64$' SHA256SUMS) || return 1
        shasum -a 256 -c <<<"$sums" && mv relish-macos-aarch64 relish && chmod +x relish || return 1
    else
        local tree=${LAB_BUILD_WORKTREE:-$HOME/github/rb-wt/wyse} target=${LAB_BUILD_TARGET:-$HOME/github/rb-wt/target-wyse}
        log "build commit $sha; relish built from it in $tree (CARGO_TARGET_DIR $target)"
        [ -d "$tree" ] || git -C "$REPO" worktree add -q --detach "$tree" "$sha" || return 1
        ( cd "$tree" && git fetch -q origin && git checkout -q --detach "$sha" && git ls-files -z | xargs -0 touch &&
            CARGO_TARGET_DIR=$target cargo build -q --release --bin relish ) || return 1
        cp "$target/release/relish" ./relish || return 1
    fi
    ./relish --version | tee -a "$L"
    netboot_script start-netboot.sh no-wipe; }

step_stopsoak(){ L=results/00-laptop.log
    log "stop the previous soak's sampler, boot-log listener and channel server"
    pkill -f 'sample(-1m)?\.sh'; pkill -f 'relish machines logs'; pkill -f stall-server.py; true; }

step_netboot(){ L=results/00-laptop.log
    [ -s art/x86_64/spike-signing-key.pub.pem ] || { echo "art/ is missing: run the fetch step"; return 1; }
    netboot_script start-netboot.sh no-wipe || return 1
    local mark; mark=$(nb_mark)
    ask "In a new terminal run:  $D/start-netboot.sh   (no wipe; it asks for your sudo password; leave it running)" || return 1
    wait_serving "$mark" "netboot started (no --reinstall" 600 || { log "netboot didn't start serving in 10 min"; return 1; }
    log "netboot is serving"; }

confirm_wipe(){
    local answer=""
    if [ -n "${LAB_CONFIRM_WIPE:-}" ]; then
        [ "$LAB_CONFIRM_WIPE" = "$LAB_NAME" ] && { log "wipe confirmed by LAB_CONFIRM_WIPE=$LAB_NAME"; return 0; }
        log "refusing to wipe: LAB_CONFIRM_WIPE says '$LAB_CONFIRM_WIPE', and this lab is '$LAB_NAME'"; return 1
    fi
    [ -n "${LAB_UNATTENDED:-}" ] && { log "refusing to wipe unattended: set LAB_CONFIRM_WIPE=$LAB_NAME"; return 1; }
    echo ">>> The install step WIPES the disks of ${NAMES[*]} and reinstalls them."
    read -r -p ">>> Type 'wipe $LAB_NAME' to go on: " answer || answer=""
    [ "$answer" = "wipe $LAB_NAME" ] && { log "wipe confirmed by the person"; return 0; }
    log "wipe not confirmed: nothing installed"; return 1
}

step_install(){ L=results/00-laptop.log
    local sent_fail="" i t mark
    # 5 Dec 2026: a restarted wipe netboot wiped the live leader, so a lab
    # that's installed is never wiped again from this folder.
    [ -e .installed ] && { log "refusing to install: .installed exists (the units are installed; delete it only to reinstall on purpose)"; return 1; }
    confirm_wipe || return 1
    netboot_script start-netboot-install.sh wipe || return 1
    mark=$(nb_mark)
    ask "Stop start-netboot.sh (Ctrl-C) if it runs, then run:  $D/start-netboot-install.sh   (WIPES and reinstalls; sudo password; leave it running)" || return 1
    wait_serving "$mark" "netboot started (INSTALL" 600 || { log "the install netboot didn't start serving in 10 min"; return 1; }
    log "reboot the units into the installer (BootNext = IP4, so disk-first units network-boot)"
    for ip in "${IPS[@]}"; do
        S "$ip" 'e=$(efibootmgr | sed -n "s/^Boot\([0-9A-F]\{4\}\)\* IP4 .*/\1/p" | head -1); efibootmgr -q -n $e && systemctl reboot' && echo "$ip reboot sent" || sent_fail="$sent_fail $ip"
    done
    # 9 Dec: unclaimed units have SSH off, so the reboot never left, and the
    # units, still listed, "installed" in 3 s.
    if [ -n "$sent_fail" ]; then
        ask "Reboot NOT sent to$sent_fail (SSH is off until a claim): press F12 on each and pick the network" || return 1
    fi
    sleep 60 # let the units drop off the LAN before waiting for them to be listed again
    for i in "${!IPS[@]}"; do
        if t=$(wait_listed "${MACS[$i]}" 1800); then
            verdict pass "${NAMES[$i]} installed: unclaimed on the LAN (relish machines) after $t s"
        else
            verdict fail "${NAMES[$i]} not listed by relish machines 30 min after the reboot"
            ask "${NAMES[$i]} didn't come up: check its monitor (press F12 and pick the network if it booted the disk)" || return 1
        fi
    done
    touch .installed
    log "marked installed: from now on start-netboot-install.sh refuses to run"
    ask "Stop start-netboot-install.sh (Ctrl-C) and run  $D/start-netboot.sh  in its place (no wipe)" || return 1; }

# operator_key: the lab's operator key for bun upgrades (#3101), made on the
# first claim and kept in <lab-dir>/operator-key; prints its public half. The
# claim puts that in every node's [upgrades] external_signing_key, and
# countersign-bun.sh signs a bun with the private half for
# `relish upgrade start --binary`. It never leaves this Mac: no image, CI run
# or release trusts it.
operator_key(){
    if [ ! -s "$D/operator-key/release.pub" ]; then
        ./relish dev keygen --out "$D/operator-key" >> "$L" 2>&1 || { log "relish dev keygen failed"; return 1; }
    fi
    cat "$D/operator-key/release.pub"
}

step_claim(){ L=results/02-claim.log
    local out rc n key
    key=$(operator_key) && [ -n "$key" ] || return 1
    log "claim with --trust-lan (isolated lab); bun upgrades countersigned with the operator key $key"
    out=$(./relish machines claim "$D/cluster" --create --name "$LAB_NAME" --faults --operator "$LAB_ROUTER" --network "$LAB_NETWORK" \
        --ssh-key "$LAB_SSH_KEY" --external-signing-key "$key" --trust-lan --yes "${IPS[@]}" 2>&1); rc=$?
    echo "$out" >> "$L"; tail -20 <<<"$out"
    [ $rc = 0 ] || { verdict fail "relish machines claim exited $rc"; return 1; }
    sleep 20; log "post-claim checks"
    { ./relish nodes; ./relish council; ./relish wtf
      for ip in "${IPS[@]}"; do S "$ip" 'echo "$(hostname -I|cut -d" " -f1) hostname=$(hostname) $(grep IMAGE_VERSION /etc/os-release) bun=$(/var/lib/reliaburger/bin/bun --version) bootorder=$(efibootmgr | sed -n "s/BootOrder: //p") wdt=$(ls /dev/watchdog* 2>/dev/null | tr "\n" " ") runtimewdt=$(systemctl show -p RuntimeWatchdogUSec --value)"'; done
    } >> "$L" 2>&1
    n=$(alive_count)
    [ "$n" = "${#IPS[@]}" ] && verdict pass "all ${#IPS[@]} claimed and alive" || verdict fail "$n of ${#IPS[@]} alive after the claim"; }

step_console(){ L=results/04-console.log
    if [ -n "${LAB_UNATTENDED:-}" ]; then verdict skip "console (#2150) not checked: no person (LAB_UNATTENDED)"; return 0; fi
    ask "Console (#2150): on each unit's monitor, is the dashboard showing, and do the keys move between its tabs? Type y/n per unit, e.g. 'y y y', or 'skip'" || return 1
    case "$ANSWER" in
        skip) verdict skip "console (#2150) not checked" ;;
        *n*) verdict fail "console (#2150): $ANSWER" ;;
        *y*) verdict pass "console (#2150): $ANSWER" ;;
        *) verdict note "console (#2150): ${ANSWER:-no answer}" ;;
    esac; }

step_chaos(){ L=results/06-chaos.log
    local i ip out rc R=./relish
    log "grant the chaos suite's operations and pressure 80/80 in [testing], then reboot every unit"
    for ip in "${IPS[@]}"; do S "$ip" 'f=/etc/reliaburger/node.toml; [ -e $f.pre-chaos ] || cp $f $f.pre-chaos; grep -q "\"saturate_capacity\"" $f && g=x || g=; sed -i "/^\[testing\]/,/^\[/{${g:+/^NEVER/}s/^    \"alter_node_state\",/    \"alter_node_state\",\n    \"provision_isolated_workloads\",\n    \"saturate_capacity\",/; s/^max_node_pressure_cpu_percent = 0/max_node_pressure_cpu_percent = 80/; s/^max_node_pressure_memory_percent = 0/max_node_pressure_memory_percent = 80/}" $f && echo "$(hostname): $(sed -n "/^\[testing\]/,/^\[/p" /etc/reliaburger/node.toml | tr -s "\n " " " | cut -c1-260)"'; done >> "$L" 2>&1
    for i in $(seq $(( ${#IPS[@]} - 1 )) -1 0); do S "${IPS[$i]}" 'systemctl reboot'; done; sleep 30
    for ip in "${IPS[@]}"; do wait_bun "$ip" 600 >/dev/null || log "$ip not back in 600 s"; done; sleep 45
    log "pressure controllers after a cold boot (#2242), then relish test --chaos --yes"
    for ip in "${IPS[@]}"; do S "$ip" 'echo "$(hostname): root=[$(cat /sys/fs/cgroup/cgroup.subtree_control)] chaos=[$(cat /sys/fs/cgroup/reliaburger-chaos/cgroup.subtree_control 2>&1)]"'; done >> "$L" 2>&1
    [ -x ./relish-chaos ] && R=./relish-chaos && log "chaos runs with $R ($($R --version))"
    ./relish nodes >> "$L" 2>&1
    out=$($R test --chaos --yes 2>&1); rc=$?
    echo "$out" >> "$L"; tail -25 <<<"$out"
    [ $rc = 0 ] && verdict pass "chaos suite passed" || verdict fail "chaos suite: not all passed (exit $rc)"; }

server_up(){
    local p cwd code
    for p in $(pgrep -f "stall-server.py.*next"); do # one serving another lab folder's next/ goes
        cwd=$(lsof -a -p "$p" -d cwd -Fn 2>/dev/null | sed -n 's/^n//p')
        [ "$cwd" = "$(pwd -P)" ] || { echo "stopping the channel server of $cwd"; kill "$p"; sleep 1; }
    done
    pgrep -f "stall-server.py.*next" >/dev/null || ( cd "$D" && { echo "### $(date -u +%FT%TZ) [laptop] stall-server.py next"; exec "$PY" -u -I "$HW/stall-server.py" next --bind "$LAB_ROUTER" --port "$LAB_CHANNEL_PORT" --flag "$D/stall.on"; } >> results/http-server.log 2>&1 & )
    sleep 2; code=$(curl -s -o /dev/null -w "%{http_code}" "$CH"); echo "channel http $code"
    [ "$code" = 200 ] || { echo "the channel at $CH doesn't answer: see results/http-server.log"; return 1; }; }

# stage <ip> <version> [extra remote command]: os-stage a version from the lab channel.
stage(){
    local out
    out=$(S "$1" "/usr/lib/reliaburger/os-stage $(os_url "$2") $2 > /tmp/os-stage.out 2>&1 || { tail -2 /tmp/os-stage.out; echo NOT-STAGED; exit 1; }; tail -1 /tmp/os-stage.out; ls /boot/EFI/Linux${3:+; $3}" 2>&1)
    echo "$out" | tee -a "$L"
    ! grep -q NOT-STAGED <<<"$out"
}

fallback_wait(){ # fallback_wait <ip> <mac> <nb_mark>: healthy on OS_NOW again
    local t0 lines
    t0=$(date +%s); sleep 60
    wait_bun "$1" 1500 "$OS_NOW" >/dev/null || { echo "NOT back on $OS_NOW in 26 min"; return 1; }
    echo "healthy on $OS_NOW $(( $(date +%s) - t0 )) s after the reboot"
    lines=$(nb_since "$3" "$2" "$1"); grep -iE "not healthy after|counted boot|out of tries|bun healthy" <<<"$lines" | cut -c1-200
    return 0; }

step_fallback(){ L=results/09-broken.log; server_up || return 1
    local T t0 lines up out
    log "#2143: stage the broken $OS_BROKEN on ${NAMES[2]} and reboot"
    stage "${IPS[2]}" "$OS_BROKEN" || { verdict fail "#2143: staging $OS_BROKEN failed, case not run"; return 1; }
    T=$(nb_mark); S "${IPS[2]}" 'systemctl reboot'
    out=$(fallback_wait "${IPS[2]}" "${MACS[2]}" "$T" 2>&1) && verdict pass "#2143: $(line 1 "$out")" || verdict fail "#2143: $(line 1 "$out")"
    echo "$out" >> "$L"
    log "#2602: stage the spent $OS_BROKEN again and reboot: it must get two fresh tries"
    stage "${IPS[2]}" "$OS_BROKEN" || { verdict fail "#2602: staging $OS_BROKEN failed, case not run"; return 1; }
    T=$(nb_mark); S "${IPS[2]}" 'systemctl reboot'
    out=$(fallback_wait "${IPS[2]}" "${MACS[2]}" "$T" 2>&1) && verdict pass "#2602: $(line 1 "$out")" || verdict fail "#2602: $(line 1 "$out")"
    echo "$out" >> "$L"
    L=results/09-outoftries.log
    log "#2581: broken $OS_BROKEN as the only ESP entry on ${NAMES[0]}: out of tries must stay up"
    T=$(nb_mark)
    stage "${IPS[0]}" "$OS_BROKEN" "mkdir -p /root/esp-keep && mv /boot/EFI/Linux/reliaburger-os_$OS_NOW.efi /root/esp-keep/ && sync && ls -l /boot/EFI/Linux; systemctl reboot" ||
        { verdict fail "#2581: staging $OS_BROKEN on ${NAMES[0]} failed: $OS_NOW left in place, case not run"; return 1; }
    t0=$(date +%s)
    while :; do
        lines=$(nb_since "$T" "${MACS[0]}" "${IPS[0]}")
        grep -qi "out of tries" <<<"$lines" && break
        [ $(( $(date +%s) - t0 )) -gt 1200 ] && { log "no out-of-tries line in 20 min"; break; }
        sleep 10
    done
    sleep 420
    lines=$(nb_since "$T" "${MACS[0]}" "${IPS[0]}"); grep -iE "not healthy after|counted boot|out of tries|reboot" <<<"$lines" | cut -c1-220 | tee -a "$L"
    up=$(S "${IPS[0]}" 'cut -d. -f1 /proc/uptime' 2>/dev/null)
    if grep -qi "out of tries" <<<"$lines" && [ -n "$up" ]; then verdict pass "#2581: out of tries, and ${NAMES[0]} stayed up ($up s)"
    else verdict fail "#2581: out-of-tries line $(grep -qi 'out of tries' <<<"$lines" && echo seen || echo missing), uptime ${up:-unreachable}"; fi
    log "restoring $OS_NOW on ${NAMES[0]}"
    S "${IPS[0]}" "mv /root/esp-keep/reliaburger-os_$OS_NOW.efi /boot/EFI/Linux/ && rm -f /boot/EFI/Linux/reliaburger-os_$OS_BROKEN+*.efi && sync && systemctl reboot"
    sleep 30; wait_bun "${IPS[0]}" 900 "$OS_NOW" >/dev/null && log "${NAMES[0]} back on $OS_NOW"; ./relish nodes >> "$L" 2>&1; }

step_cable(){ L=results/09-cable.log; server_up || return 1
    local ip=${IPS[1]} name=${NAMES[1]} T0 t
    log "#2245: the good $OS_NEXT staged on $name with its network cable out for both tries"
    stage "$ip" "$OS_NEXT" || { verdict fail "#2245: staging $OS_NEXT failed, case not run"; return 1; }
    if cable_automated 1; then
        T0=$(date +%s); S "$ip" 'systemctl reboot'
        sleep "${LAB_CABLE_PULL_DELAY:-3}"
        cable_out 1 || { verdict fail "#2245: the cable pull didn't happen"; return 1; }
        log "$name cable out $(( $(date +%s) - T0 )) s after the reboot; back in after ${LAB_CABLE_OUT_SECS:-900} s"
        sleep "${LAB_CABLE_OUT_SECS:-900}"
        cable_in 1 || { verdict fail "#2245: the cable didn't come back"; return 1; }
        log "$name cable back in"
    else
        ask "Get ready to unplug $name's NETWORK cable (leave power on). Press Enter, then pull it within 10 s of the reboot" || return 1
        T0=$(date +%s); S "$ip" 'systemctl reboot'; log "$name reboot sent; pull the cable now"
        ask "Watch $name's monitor. Press Enter when it shows the dashboard again on the OLD version ($OS_NOW) after two failed tries; type the time if you noted it" || return 1
        log "fallback with the cable out: about $(( $(date +%s) - T0 )) s from reboot to the person's Enter"
        ask "Plug $name's network cable back in" || return 1
    fi
    if t=$(wait_bun "$ip" 600 "$OS_NOW"); then verdict pass "#2245: $name fell back to $OS_NOW with the cable out ($(( $(date +%s) - T0 )) s from the reboot to reachable)"
    else verdict fail "#2245: $name not on $OS_NOW after the cable came back (it runs '$(os_version "$ip")')"; fi
    S "$ip" "journalctl -b -1 --no-pager -o short-precise 2>/dev/null | grep -iE 'boot-check|not healthy|no IPv4' | tail -5; rm -f /boot/EFI/Linux/reliaburger-os_$OS_NEXT+*.efi" >> "$L" 2>&1; }

step_update(){ L=results/10-upgrade.log; server_up || return 1
    local t0 seen="" o s cur prev="" n ip i done_all=""
    log "apply nginx6 and the tick job"; ./relish apply "$HW/workloads/nginx6.toml" --wait >> "$L" 2>&1
    L=results/10-stall.log
    log "#2418/#2625: stalling server on, then relish os upgrade to $OS_NEXT: expect 'download stalled for 60 s' within ~70 s"
    touch stall.on; (./relish os upgrade --channel "$CH" --key next/lab-signing-key.pub.pem >> results/10-stall-upgrade.out 2>&1 &)
    t0=$(date +%s)
    for i in $(seq 1 60); do
        o=$(./relish os status 2>&1)
        if grep -qi "stalled" <<<"$o"; then seen=1; echo "$o" >> "$L"; break; fi
        sleep 5
    done
    [ -n "$seen" ] && verdict pass "#2418: stall reported after $(( $(date +%s) - t0 )) s" || { verdict fail "#2418: no stall reported in 300 s"; ./relish os status >> "$L" 2>&1; }
    o=$(grep STALL results/http-server.log 2>/dev/null); tail -3 <<<"$o" >> "$L"
    rm -f stall.on; sleep 3; log "stalling off; resume the rollout"; ./relish os resume >> "$L" 2>&1
    L=results/10-upgrade.log; log "follow the rollout to $OS_NEXT"; t0=$(date +%s)
    while :; do
        s=$(./relish os status 2>&1); cur=$(grep -E "^($(IFS='|'; echo "${NAMES[*]}"))|rollout" <<<"$s")
        [ "$cur" != "$prev" ] && { echo "--- $(date -u +%T)"; echo "$cur"; nginx_line; } >> "$L"; prev=$cur
        n=0; for ip in "${IPS[@]}"; do [ "$(os_version "$ip")" = "$OS_NEXT" ] && n=$((n + 1)); done
        [ "$n" = "${#IPS[@]}" ] && grep -qiE "complete|finished|idle|done" <<<"$s" && { done_all=1; break; }
        [ $(( $(date +%s) - t0 )) -gt 3600 ] && break
        sleep 10
    done
    ./relish nodes >> "$L" 2>&1
    if [ -n "$done_all" ]; then
        verdict pass "rollout: all ${#IPS[@]} on $OS_NEXT in $(( $(date +%s) - t0 )) s"
        echo "$OS_NEXT" > results/.os-now; OS_NOW=$OS_NEXT
    else verdict fail "rollout to $OS_NEXT not done in 60 min ($n of ${#IPS[@]})"; fi; }

step_bootorder(){ L=results/11-bootorder.log
    local ip=${IPS[1]} T t rc lines
    log "#2603: ${NAMES[1]} network-first, reboot with netboot serving"
    T=$(nb_mark)
    S "$ip" 'efibootmgr | sed -n "s/^BootOrder: //p" > /root/bootorder.orig; net=$(efibootmgr | sed -n "s/^Boot\([0-9A-F]\{4\}\)\* IP4 .*/\1/p" | head -1); rest=$(tr "," "\n" < /root/bootorder.orig | grep -vx "$net" | paste -sd, -); efibootmgr -q -o "$net,$rest" && efibootmgr | sed -n "s/^BootOrder: //p"; systemctl reboot' >> "$L" 2>&1
    sleep 20
    t=$(wait_bun "$ip" 600); rc=$?
    lines=$(nb_any_since "$T"); lines=$(grep -E "${MACS[1]}" <<<"$lines" | grep -E "dhcp|tftp|http" | cut -c1-200)
    echo "$lines" >> "$L"
    if [ $rc = 0 ]; then verdict pass "#2603: Bun active at +$(( t + 20 )) s, after $(grep -c . <<<"$lines") netboot lines for it"
    else verdict fail "#2603: ${NAMES[1]} not back in 620 s"; fi
    S "$ip" 'efibootmgr -q -o $(cat /root/bootorder.orig) && efibootmgr | sed -n "s/^BootOrder: //p"' >> "$L" 2>&1; }

step_netbootoff(){ L=results/00-laptop.log
    ask "Stop netboot: Ctrl-C in its terminal (the boot-log listener takes UDP 6666 next)" || return 1
    ( exec ./relish machines logs --interface "$LAB_INTERFACE" --dir results/bootlogs-listener >> results/22-bootlogs-stream.log 2>&1 & )
    log "boot-log listener started"; }

step_reboots(){ L=results/08-reboots.log
    local ip=${IPS[0]} name=${NAMES[0]} i start times=""
    log "ten warm reboots of $name"
    for i in $(seq 1 10); do
        start=$(date +%s); S "$ip" systemctl reboot; sleep 20
        wait_bun "$ip" 900 >/dev/null || { verdict fail "reboot $i: Bun not back in 900 s"; return 0; }
        until alive "$name"; do
            sleep 3
            [ $(( $(date +%s) - start )) -gt 900 ] && { verdict fail "reboot $i: Bun up but $name not alive in 900 s"; return 0; }
        done
        echo "reboot $i: $(( $(date +%s) - start )) s to bun active and alive ($(date -u +%T))" | tee -a "$L"
        times="$times $(( $(date +%s) - start ))"
        sleep 30
    done
    verdict pass "10 of 10 warm reboots back, $(tr ' ' '\n' <<<"${times# }" | sort -n | sed -n '1p;$p' | paste -sd- -) s each"
    ./relish apps >> "$L" 2>&1; }

step_drills(){ L=results/21-drills.log
    local out leader lip="" i
    if bash "$HW/drill.sh" "${IPS[1]}" "${NAMES[1]}" kill >> "$L" 2>&1; then verdict pass "SIGKILL of Bun on ${NAMES[1]}: back"; else verdict fail "SIGKILL of Bun on ${NAMES[1]}: see $L"; fi
    sleep 60
    out=$(./relish council status 2>&1); leader=$(awk '/^Leader/{print $2}' <<<"$out")
    for i in "${!NAMES[@]}"; do [ "${NAMES[$i]}" = "$leader" ] && lip=${IPS[$i]}; done
    [ -n "$lip" ] || { verdict fail "no leader to reboot (council status: $(line 1 "$out"))"; return 0; }
    if bash "$HW/drill.sh" "$lip" "$leader" reboot >> "$L" 2>&1; then verdict pass "reboot of the leader $leader: back"; else verdict fail "reboot of the leader $leader: see $L"; fi; }

step_power(){ L=results/24-power.log
    local ip=${IPS[0]} name=${NAMES[0]} plug=${POWER_PLUGS[0]} T0 t
    log "power pull on $name (a follower with nginx)"; ./relish apps >> "$L" 2>&1
    if [ -n "$plug" ]; then
        power_off "$plug" || { verdict fail "plug $plug didn't switch off: power pull not run"; return 1; }
        log "$name power off (plug $plug)"; sleep "${LAB_POWER_OFF_SECS:-10}"
        power_on "$plug" || { verdict fail "plug $plug didn't switch back on"; return 1; }
        log "$name power on (plug $plug)"
    else
        ask "Pull $name's POWER cable, wait 10 s, plug it back in" || return 1
    fi
    T0=$(date +%s); sleep 20
    if t=$(wait_bun "$ip" 900); then verdict pass "power pull: $name Bun active about $(( $(date +%s) - T0 )) s after power came back"
    else verdict fail "power pull: $name Bun not active 920 s after power came back"; fi
    sleep 30; { ./relish nodes; ./relish apps; } >> "$L" 2>&1
    S "$ip" 'journalctl -b -1 -n 3 --no-pager; btrfs device stats / 2>/dev/null | grep -v " 0$"; true' >> "$L" 2>&1; }

step_pf(){ L=results/25-pf.log
    local ip=${IPS[0]} name=${NAMES[0]} i t0
    log "cut $name's network at the router: replicas move off and come back"
    ./relish apps >> "$L" 2>&1
    if [ "$LAB_MAC_PF" = 1 ]; then
        pf_cut "$ip" "$name" >> "$L" 2>&1 || { verdict fail "pfctl didn't cut $name"; pf_restore >> "$L" 2>&1; return 1; }
        log "$name cut with pfctl (anchor $CUT_ANCHOR)"
    else
        ask "Cut $name's network at the router (block $ip both ways); press Enter once it's cut" || return 1
    fi
    log "note: units that share a switch still reach each other; the cut is between $name and the router"
    for i in $(seq 1 24); do sleep 10; echo "+$((i * 10)) s: $(nginx_line)"; done >> "$L"
    if [ "$LAB_MAC_PF" = 1 ]; then
        pf_restore >> "$L" 2>&1 || { verdict fail "pfctl didn't restore $name"; return 1; }
        log "$name restored"
    else
        ask "Restore $name's network at the router" || return 1
    fi
    for i in $(seq 1 12); do sleep 10; echo "+$((i * 10)) s after restore: $(nginx_line)"; done >> "$L"
    t0=$(date +%s)
    until alive "$name"; do
        [ $(( $(date +%s) - t0 )) -gt 600 ] && { verdict fail "network cut: $name not alive 10 min after the restore"; return 0; }
        sleep 5
    done
    verdict pass "network cut: $name alive again after the restore"; }

# The #2109 failover address (image/tests/failover-trio.sh on the hardware):
# a plain move, a crash of the holder, and the address staying put when the
# crashed node comes back. The Mac probes it every 200 ms.
holder(){ ./relish addresses -o json > results/.addresses.json 2>/dev/null || return 0; "$PY" -I "$GAPS" holder results/.addresses.json front 2>/dev/null || true; }
wait_for_holder(){
    local not=$1 end h
    end=$(( $(date +%s) + $2 ))
    while [ "$(date +%s)" -lt "$end" ]; do
        h=$(holder); [ -n "$h" ] && [ "$h" != "$not" ] && { echo "$h"; return 0; }
        sleep 1
    done
    return 1
}
gap(){ "$PY" -I "$GAPS" gap results/30-probe.log "$1" "$2"; }
step_failover(){ L=results/30-failover.log
    [ -n "$LAB_FAILOVER_ADDRESS" ] || { verdict skip "#2109: no failover_address in lab.toml"; return 0; }
    local cur nxt since g rc victim i vi=0 plug end moved="" h
    local handover=${HANDOVER_BUDGET:-10} crash=${CRASH_BUDGET:-15} sticky=${STICKY_SECONDS:-120}
    printf '[address.front]\nnetwork = "%s/%s"\nserves = "ingress"\n' "$LAB_FAILOVER_ADDRESS" "${LAB_NETWORK#*/}" > results/address.toml
    ./relish apply -f results/address.toml >> "$L" 2>&1
    cur=$(wait_for_holder "" 60) || { verdict fail "#2109 declared: nobody took $LAB_FAILOVER_ADDRESS in 60 s"; return 0; }
    log "declared: $cur holds $LAB_FAILOVER_ADDRESS"
    "$PY" -I "$GAPS" probe "http://$LAB_FAILOVER_ADDRESS/" results/30-probe.log & PROBER=$!
    sleep 5
    since=$(now_ms); ./relish addresses move front >> "$L" 2>&1
    if nxt=$(wait_for_holder "$cur" 60); then
        sleep 3; g=$(gap "$since" "$handover"); rc=$?
        [ $rc = 0 ] && verdict pass "#2109 move: $cur -> $nxt, $g" || verdict fail "#2109 move: $cur -> $nxt, $g"
        cur=$nxt
    else verdict fail "#2109 move: no new holder in 60 s"; fi
    victim=$cur
    for i in "${!NAMES[@]}"; do [ "${NAMES[$i]}" = "$victim" ] && vi=$i; done
    plug=${POWER_PLUGS[$vi]}
    since=$(now_ms)
    if [ -n "$plug" ]; then power_off "$plug" >> "$L" 2>&1 || log "plug $plug didn't switch off"
    else S "${IPS[$vi]}" 'echo 1 > /proc/sys/kernel/sysrq; echo b > /proc/sysrq-trigger' >/dev/null 2>&1 & fi
    if nxt=$(wait_for_holder "$victim" 90); then
        sleep 3; g=$(gap "$since" "$crash"); rc=$?
        [ $rc = 0 ] && verdict pass "#2109 crash of $victim ($([ -n "$plug" ] && echo power off || echo sysrq reset)): $nxt took over, $g" ||
            verdict fail "#2109 crash of $victim: $nxt took over, $g"
        cur=$nxt
    else verdict fail "#2109 crash of $victim: no new holder in 90 s"; fi
    [ -n "$plug" ] && { sleep 10; power_on "$plug" >> "$L" 2>&1 || log "plug $plug didn't switch back on"; }
    end=$(( $(date +%s) + 600 ))
    while [ "$(alive_count)" != "${#IPS[@]}" ] && [ "$(date +%s)" -lt "$end" ]; do sleep 5; done
    if [ "$(alive_count)" != "${#IPS[@]}" ]; then verdict fail "#2109: $victim not back in 600 s, sticky not checked"
    else
        end=$(( $(date +%s) + sticky ))
        while [ "$(date +%s)" -lt "$end" ]; do h=$(holder); [ "$h" != "$cur" ] && { moved=${h:-nobody}; break; }; sleep 2; done
        [ -z "$moved" ] && verdict pass "#2109 sticky: $cur kept it for $sticky s after $victim came back" || verdict fail "#2109 sticky: moved to $moved"
    fi
    kill "$PROBER" 2>/dev/null; PROBER=""; }

step_soak(){ L=results/20-soak.log
    log "soak: nginx6 and the tick job every minute, sampled each minute"
    ./relish apply "$HW/workloads/nginx6.toml" --wait >> "$L" 2>&1
    ./relish apply "$HW/workloads/soak-tick.toml" >> "$L" 2>&1
    ( exec caffeinate -i bash "$HW/sample.sh" "$D/results/20-soak-resources.csv" 60 0 "${IPS[@]}" >/dev/null 2>&1 & )
    verdict note "soak started: results/20-soak-resources.csv, one row a minute per node; stop it with the stopsoak step"; }

step_record(){
    local args=(--lab "$LAB_NAME" --steps "${ALL[*]}" --relish "$(./relish --version 2>/dev/null)" --os "${OS_NOW:--} ${OS_NEXT:--} ${OS_BROKEN:--}")
    [ -n "${LAB_RELEASE:-}" ] && args+=(--release "$LAB_RELEASE")
    "$PY" -I "$HW/record.py" "$D" "${LAB_RECORD_DIR:-$REPO/docs/qualification}" "${args[@]}"; }

# --- the lane ----------------------------------------------------------------

# who <step>: whether a step runs by itself or asks a person, given lab.toml.
who(){
    case $1 in
        netboot|netbootoff) echo "asks a person (netboot needs sudo in a terminal of its own)" ;;
        install) echo "asks a person: wipes only after LAB_CONFIRM_WIPE=$LAB_NAME or typing 'wipe $LAB_NAME'" ;;
        console) echo "asks a person (optional; LAB_UNATTENDED records it as not checked)" ;;
        cable) cable_automated 1 && echo "automated (${CABLE_PLUGS[1]:+plug ${CABLE_PLUGS[1]}}${CABLE_DOWN[1]:+router link-down})" || echo "asks a person (no cable_plug or cable_down for ${NAMES[1]})" ;;
        power) [ -n "${POWER_PLUGS[0]}" ] && echo "automated (plug ${POWER_PLUGS[0]})" || echo "asks a person (no power_plug for ${NAMES[0]})" ;;
        pf) [ "$LAB_MAC_PF" = 1 ] && echo "automated (pfctl on this Mac, needs sudo)" || echo "asks a person (mac_pf = false)" ;;
        failover) [ -n "$LAB_FAILOVER_ADDRESS" ] && echo "automated" || echo "skipped (no failover_address)" ;;
        record) echo "automated (runs every time)" ;;
        *) echo "automated" ;;
    esac
}

steps=()
for s in "$@"; do
    case " all plan ${KNOWN[*]} " in *" $s "*) ;; *) echo "run-lab.sh: unknown step '$s' (steps: ${KNOWN[*]})" >&2; exit 2 ;; esac
done
if [ "$1" = plan ]; then
    echo "lab $LAB_NAME, $D"
    for s in "${ALL[@]}"; do
        state="to run"; [ -e "results/.done-$s" ] && state="done"
        printf '%-10s %-6s %s\n' "$s" "$state" "$(who "$s")"
    done
    exit 0
fi
for s in "${KNOWN[@]}"; do
    case " $* " in *" $s "*|*" all "*) ;; *) continue ;; esac
    [ "$s" = fetch ] && case " $* " in *" fetch "*) ;; *) continue ;; esac
    steps+=("$s")
done
for s in "${steps[@]}"; do
    if [ "$s" != record ] && [ -e "results/.done-$s" ]; then echo "skip $s (done; rm results/.done-$s to redo)"; continue; fi
    echo; echo "======== $s ($(date -u +%T)) $(who "$s")"
    STEP=$s
    if "step_$s"; then
        [ "$s" = record ] || touch "results/.done-$s"
    else
        echo "step $s FAILED: fix it and run again"; exit 1
    fi
done
echo; echo "Finished. Results in $D/results"
