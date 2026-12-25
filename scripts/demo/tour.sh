#!/usr/bin/env bash
#
# The homepage's five-minute tour, run for real, as a script (Z5.3).
#
# It reads the tour's commands from docs/website/index.html (the elements
# marked data-tour), types each one with a short human-like delay, runs it and
# shows its output. Where the tour tells a person to wait, it waits by polling
# the cluster's real state, then says how long the wait really took, so the
# recording can trim idle time without hiding it.
#
# Usage:
#   scripts/demo/tour.sh --check
#       Check that the script knows how to run every command on the homepage,
#       then exit. tests/suite/website.rs runs this.
#   scripts/demo/tour.sh [--install VERSION | --setup DEV_BINARIES_DIR]
#       Run the tour. With neither option it needs a running quickstart
#       cluster and starts at `relish apply`. With --install it runs the
#       install line for real, with RELIABURGER_VERSION=VERSION so it fetches
#       that published release whatever the live site's default is, then puts
#       the installed relish on PATH. With --setup it builds the cluster with
#       `relish setup --quickstart --development-binaries DEV_BINARIES_DIR`,
#       the same setup the install line runs, with binaries from this checkout.
#   scripts/demo/tour.sh --record CAST [--install VERSION | --setup DEV_BINARIES_DIR]
#       Record the run with asciinema into CAST (110x32, idle time cut to
#       2 s), then play the setup step SETUP_SPEEDUP (4) times faster. Setup
#       redraws its timers several times a second, so idle trimming alone
#       would leave a minute and a half of VM boots. Both are said on screen.
#       Each step of the tour starts with a bold "» Title" line, and the
#       recording gets a marker there with the same title, which
#       asciinema-player shows as a chapter on its progress bar ([ and ]
#       jump between them).
#   ... [--api-port PORT] [--ingress-port PORT] [--registry-port PORT]
#       Give the tour's cluster these host ports instead of the defaults
#       (19117, 18080, 15050), so it can run beside another laptop cluster.
#       --install and --setup pass them to `relish setup --quickstart`, and
#       the tour's requests use the ingress port. The recording says so and
#       shows the commands with the ports it really used.
#
# Once the cluster exists, scripts/demo/resources.py samples every node VM
# every five seconds (#671): Bun's memory and CPU, the whole guest's, and the
# guest's network traffic. Each wait ends with a one-line readout of the
# latest sample, so a recording shows the cluster's footprint at the moment
# it describes, and the tour ends with each measure's average and peak.
#
# Environment:
#   RELISH             the relish binary to run (default: the one on PATH)
#   RELIABURGER_HOME   where --install puts relish (default: ~/.reliaburger)
#   DEMO_RESOURCES=0   don't measure the tour's resource use
#   DEMO_RESOURCES_OUT keep the samples there as resources.csv and steps.tsv,
#                      with cpu.svg, memory.svg and network.svg charts
#
# The script needs bash 3.2 (macOS's /bin/bash), so no associative arrays.

set -euo pipefail

REPO_DIR="$(cd "$(dirname "$0")/../.." && pwd)"
PAGE="${REPO_DIR}/docs/website/index.html"
BURGER_URL="https://reliaburger.com/demo/burger.tar.gz"
BURGER_FETCH="curl -fsSL ${BURGER_URL} | tar xz"
# The example policies, from the release's tag: the demo archive is
# built from the tag too, so the tour never needs a file the release lacks.
PLATFORM_FETCH="curl -fsSLO https://raw.githubusercontent.com/reliaburger/reliaburger/v0.4.0/examples/policies/platform.toml"
POLICY_TEST="relish policy test -f platform.toml -f burger/burger.toml"
AGENT_TOKEN='AGENT=$(relish token create --name burger-agent --agent --role deployer --namespaces default --ttl 1h)'
PROPOSE='relish agent propose scale patty --replicas 2 --reason "a double is plenty" --token "$AGENT"'
# The burger as the page shows it, on the default ingress port.
BURGER="curl http://burger.localhost:18080"
# The burger's layers, top to bottom, each its own app.
LAYERS="top-bun lettuce tomato cheese patty bottom-bun"
# The till, the tour's app with a volume, and the node it's drained off.
# Nobody knows in advance which node the till lands on, so the page asks it
# into a shell variable, as the agent step does with its token.
TILL="curl http://till.localhost:18080"
TILL_NODE_LINE='NODE=$(curl -s http://till.localhost:18080/node)'
DRAIN_TILL='relish drain "$NODE" --move-volumes --no-wait'
DRAIN_STATUS='relish drain status "$NODE"'
UNCORDON='relish uncordon "$NODE"'

IDLE_LIMIT=2
SETUP_SPEEDUP=4

BATCH_ID=""
TILL_NODE=""
NODE=""
MODE="run"
SETUP_BINARIES=""
INSTALL_VERSION=""
CAST=""
INGRESS_PORT=18080
# Port options for `relish setup --quickstart`, each with a leading space.
SETUP_PORTS=""
port_number() {
    [[ "$2" =~ ^[0-9]+$ ]] || { echo "$1 needs a port number" >&2; exit 64; }
}
while [[ $# -gt 0 ]]; do
    case "$1" in
        --check) MODE="check"; shift ;;
        --setup) SETUP_BINARIES="${2:?--setup needs a directory}"; shift 2 ;;
        --install) INSTALL_VERSION="${2:?--install needs a version, such as v0.1.1}"; shift 2 ;;
        --record) MODE="record"; CAST="${2:?--record needs a file}"; shift 2 ;;
        --api-port | --registry-port)
            port_number "$1" "${2:-}"; SETUP_PORTS="${SETUP_PORTS} $1 $2"; shift 2 ;;
        --ingress-port)
            port_number "$1" "${2:-}"; INGRESS_PORT="$2"; SETUP_PORTS="${SETUP_PORTS} $1 $2"; shift 2 ;;
        *) echo "unknown argument: $1" >&2; exit 64 ;;
    esac
done
if [[ -n "${SETUP_BINARIES}" && -n "${INSTALL_VERSION}" ]]; then
    echo "--install and --setup are alternatives; pass one" >&2
    exit 64
fi
BURGER_SENT="http://burger.localhost:${INGRESS_PORT}"
TILL_SENT="http://till.localhost:${INGRESS_PORT}"
# Set when this script runs inside its own recording, so the narration only
# mentions trimming and speed-ups that really happen.
RECORDING="${TOUR_RECORDING:-}"

# The text of every <code data-tour> element, one per line, entities decoded.
tour_commands() {
    grep -o '<code data-tour>[^<]*</code>' "${PAGE}" \
        | sed -e 's/<code data-tour>//' -e 's/<\/code>//' \
              -e 's/&lt;/</g' -e 's/&gt;/>/g' -e 's/&quot;/"/g' -e "s/&#39;/'/g" -e 's/&amp;/\&/g'
}

# Every command the tour shows must be one this script knows how to run and
# wait for. A new or changed command fails here, and so in CI, until the
# script learns it.
known_command() {
    case "$1" in
        "curl -fsSL https://reliaburger.com/install.sh | sh -s -- --laptop" \
        | "relish verify" \
        | "${BURGER_FETCH}" \
        | "relish build burger/burger.toml" \
        | "relish images" \
        | "relish apply burger/burger.toml" \
        | "relish status" \
        | "relish apps counter" \
        | "relish apps patty" \
        | "relish council status" \
        | "${BURGER}" \
        | "relish batch submit burger/jobs.toml" \
        | "relish batch watch 1" \
        | "relish jobs" \
        | "relish fault partition lettuce --from counter --duration 30s --acknowledge" \
        | "relish apply burger/cheese-v2.toml" \
        | "relish apply burger/patty-v3.toml" \
        | "relish history patty" \
        | "relish apply burger/triple-patty.toml" \
        | "${AGENT_TOKEN}" \
        | "${PROPOSE}" \
        | "relish proposal approve 1 --yes" \
        | "relish undo 1 --yes" \
        | "${PLATFORM_FETCH}" \
        | "${POLICY_TEST}" \
        | "relish fault kill patty --acknowledge" \
        | "relish timeline --app patty" \
        | "relish path counter --to patty" \
        | "relish metrics counter" \
        | "relish fault delay patty 300ms --from counter --duration 2m --acknowledge" \
        | "relish path counter --to patty --count 3" \
        | "relish dashboard" \
        | "relish apply burger/till.toml" \
        | "${TILL}" \
        | "${TILL_NODE_LINE}" \
        | "${DRAIN_TILL}" \
        | "${DRAIN_STATUS}" \
        | "${UNCORDON}" \
        | "relish delete till" \
        | "relish local stop node-3" \
        | "relish inspect counter" \
        | "relish wtf" \
        | "relish wtf --short" \
        | "relish local destroy --yes" \
        | "relish uninstall" \
        | "relish manual tour") return 0 ;;
        *) return 1 ;;
    esac
}

if [[ "${MODE}" == "check" ]]; then
    count=0
    unknown=0
    while IFS= read -r command; do
        count=$((count + 1))
        if ! known_command "${command}"; then
            echo "scripts/demo/tour.sh doesn't know how to run: ${command}" >&2
            unknown=1
        fi
    done < <(tour_commands)
    if [[ "${count}" -lt 10 ]]; then
        echo "found only ${count} tour commands in ${PAGE}; did the markup change?" >&2
        exit 1
    fi
    exit "${unknown}"
fi

if [[ "${MODE}" == "record" ]]; then
    command -v asciinema >/dev/null || { echo "asciinema isn't installed" >&2; exit 1; }
    inner="$(cd "$(dirname "$0")" && pwd)/$(basename "$0")"
    if [[ -n "${SETUP_BINARIES}" ]]; then
        inner="${inner} --setup ${SETUP_BINARIES}"
    elif [[ -n "${INSTALL_VERSION}" ]]; then
        inner="${inner} --install ${INSTALL_VERSION}"
    fi
    inner="${inner}${SETUP_PORTS}"
    # The title names the release the recording installed, so
    # tests/suite/website.rs can check it against install.sh's default.
    TITLE_VERSION="development build"
    if [[ -n "${INSTALL_VERSION}" && -z "${SETUP_BINARIES}" ]]; then
        TITLE_VERSION="${INSTALL_VERSION#v}"
    fi
    TOUR_RECORDING=1 asciinema rec --headless --overwrite --return \
        --window-size 110x32 --idle-time-limit "${IDLE_LIMIT}" \
        --title "Reliaburger ${TITLE_VERSION}: the five-minute tour" -c "${inner}" "${CAST}"
    # Play setup faster: divide the gaps between its first and last lines.
    # asciicast v3 stores each event's gap since the previous one.
    python3 - "${CAST}" "${SETUP_SPEEDUP}" <<'PYTHON'
import json, re, sys
path, factor = sys.argv[1], float(sys.argv[2])
lines = open(path, encoding="utf-8").read().splitlines()
header, events = json.loads(lines[0]), [json.loads(line) for line in lines[1:]]
# The recorder's absolute path and shell say nothing about the tour.
header.pop("command", None)
header.pop("env", None)
start = next((i for i, e in enumerate(events) if "faster than it ran" in str(e[2])), None)
if start is not None:
    end = next(i for i, e in enumerate(events[start:], start) if "ready in" in str(e[2]))
    for event in events[start + 1 : end + 1]:
        event[0] = round(event[0] / factor, 3)
# A marker at each step's "» Title" line. asciicast v3 stores each event's
# gap since the one before, so the marker takes the line's gap and the line
# follows it with none; v2 stores absolute times.
heading = re.compile("\x1b\\[1m» ([^\x1b]+)\x1b\\[0m")
marked = []
for event in events:
    if event[1] == "o":
        for found in heading.finditer(event[2]):
            marked.append([event[0], "m", found.group(1)])
            if header.get("version") == 3:
                event[0] = 0.0
    marked.append(event)
with open(path, "w", encoding="utf-8") as cast:
    cast.write(json.dumps(header) + "\n")
    for event in marked:
        cast.write(json.dumps(event, ensure_ascii=False) + "\n")
PYTHON
    exit 0
fi

cd "${REPO_DIR}"
if [[ -n "${INSTALL_VERSION}" ]]; then
    # Where the installer puts relish; the installed one must win over any
    # other relish on PATH.
    PATH="${RELIABURGER_HOME:-${HOME}/.reliaburger}/bin:${PATH}"
    export RELIABURGER_VERSION="${INSTALL_VERSION}"
elif [[ -n "${RELISH:-}" ]]; then
    PATH="$(cd "$(dirname "${RELISH}")" && pwd):${PATH}"
fi
if [[ -z "${INSTALL_VERSION}" ]]; then
    command -v relish >/dev/null || { echo "relish isn't on PATH; set RELISH" >&2; exit 1; }
fi

# The build step unpacks burger/ into the current directory. It runs in a
# scratch directory instead, so the checkout stays clean; `examples` there
# points back at the repository for the unpublished-tarball fallback.
BURGER_WORK=$(mktemp -d)
ln -s "${REPO_DIR}/examples" "${BURGER_WORK}/examples"

RESOURCES="${REPO_DIR}/scripts/demo/resources.py"
RESOURCES_HOME="${RELIABURGER_HOME:-${HOME}/.reliaburger}"
SAMPLER_PID=""
SAMPLER_START=""

stop_sampling() {
    if [[ -n "${SAMPLER_PID}" ]]; then
        kill -TERM "${SAMPLER_PID}" 2>/dev/null || true
        wait "${SAMPLER_PID}" 2>/dev/null || true
        SAMPLER_PID=""
    fi
}
trap 'stop_sampling; rm -rf "${BURGER_WORK}"' EXIT

# Start sampling the quickstart cluster's VMs, once it exists. Without
# python3 or a cluster the tour runs unmeasured.
start_sampling() {
    if [[ -n "${SAMPLER_PID}" || "${DEMO_RESOURCES:-1}" == 0 ]] \
        || [[ ! -f "${RESOURCES_HOME}/clusters/laptop/state.json" ]] \
        || ! command -v python3 >/dev/null; then
        return 0
    fi
    SAMPLER_START=$(date +%s)
    printf '0\tcluster up\n' >"${BURGER_WORK}/steps.tsv"
    python3 "${RESOURCES}" sample --quickstart "${RESOURCES_HOME}" --interval 5 \
        --start "${SAMPLER_START}" --csv "${BURGER_WORK}/resources.csv" 2>"${BURGER_WORK}/resources.log" &
    SAMPLER_PID=$!
}

BOLD=$'\033[1m'
DIM=$'\033[2m'
GREEN=$'\033[32m'
RESET=$'\033[0m'

# A comment line, the way a person would narrate at a shell prompt.
say() {
    printf '%s# %s%s\n' "${DIM}" "$*" "${RESET}"
}

# The title of the tour step that command $1 opens, after command $2, or
# nothing when $1 carries on a step. The titles follow the manual's
# five-minute tour, shortened to fit a chapter list.
step_title() {
    case "$1" in
        "curl -fsSL https://reliaburger.com/install.sh | sh -s -- --laptop") echo "Install" ;;
        "${BURGER_FETCH}") echo "Build the burger" ;;
        "relish apply burger/burger.toml") echo "Run it" ;;
        "${BURGER}") [[ "$2" == "relish council status" ]] && echo "The burger" ;;
        "relish batch submit burger/jobs.toml") echo "Cook a batch" ;;
        "relish fault partition lettuce --from counter --duration 30s --acknowledge") echo "Cut a layer off" ;;
        "relish apply burger/cheese-v2.toml") echo "Roll forward" ;;
        "relish apply burger/patty-v3.toml") echo "Roll back" ;;
        "relish apply burger/triple-patty.toml") echo "Scale up" ;;
        "${AGENT_TOKEN}") echo "An agent asks" ;;
        "${PLATFORM_FETCH}") echo "House rules" ;;
        "relish fault kill patty --acknowledge") echo "Kill a patty" ;;
        "relish path counter --to patty") echo "The whole path" ;;
        "relish metrics counter") echo "Metrics" ;;
        "relish fault delay patty 300ms --from counter --duration 2m --acknowledge") echo "Slow it down" ;;
        "relish dashboard") echo "Dashboard" ;;
        "relish apply burger/till.toml") echo "Move a database" ;;
        "relish local stop node-3") echo "Lose a node" ;;
        "relish wtf") echo "What's wrong?" ;;
    esac
    return 0
}

# A step's bold title line. The recording's post-processing puts a chapter
# marker on it.
step_heading() {
    printf '%s» %s%s\n' "${BOLD}" "$1" "${RESET}"
}

# Type a command at a prompt, a character at a time.
type_command() {
    local text="$1" i
    printf '%s$%s ' "${GREEN}${BOLD}" "${RESET}"
    sleep 0.3
    for ((i = 0; i < ${#text}; i++)); do
        printf '%s' "${text:i:1}"
        sleep "0.0$((RANDOM % 3 + 1))"
    done
    sleep 0.3
    printf '\n'
}

# Type a command, then run exactly what was typed. Commands that report a
# problem on purpose (a DEGRADED path, wtf's warnings) exit non-zero; the
# tour carries on, as a person would.
show() {
    type_command "$1"
    eval "$1" || true
    printf '\n'
    sleep 1
}

# The same, in the build step's scratch directory.
show_in_work() {
    type_command "$1"
    (cd "${BURGER_WORK}" && eval "$1") || true
    printf '\n'
    sleep 1
}

# Whether the published demo archive holds exactly the repository's
# examples/demo/burger, so the tour can show the real download.
live_burger_matches_repository() {
    local live
    live=$(mktemp -d)
    curl -fsSL "${BURGER_URL}" 2>/dev/null | tar xz -C "${live}" 2>/dev/null \
        && diff -rq "${live}/burger" "${REPO_DIR}/examples/demo/burger" >/dev/null 2>&1
    local matches=$?
    rm -rf "${live}"
    return "${matches}"
}

# Poll a check function until it succeeds, then say how long it took.
# $1: what we're waiting for, $2: timeout in seconds, $3...: the check.
wait_for() {
    local what="$1" limit="$2" start elapsed
    shift 2
    start=$(date +%s)
    say "waiting for ${what}"
    until "$@"; do
        elapsed=$(( $(date +%s) - start ))
        if [[ "${elapsed}" -ge "${limit}" ]]; then
            say "gave up after ${elapsed} s"
            exit 1
        fi
        sleep 2
    done
    elapsed=$(( $(date +%s) - start ))
    say "done after ${elapsed} s"
    resource_readout "${what}"
}

# Note step $1 for the charts and narrate the latest sample.
resource_readout() {
    local line
    if [[ -z "${SAMPLER_PID}" ]]; then
        return 0
    fi
    printf '%s\t%s\n' "$(( $(date +%s) - SAMPLER_START ))" "$1" >>"${BURGER_WORK}/steps.tsv"
    line=$(python3 "${RESOURCES}" readout --csv "${BURGER_WORK}/resources.csv" 2>/dev/null || true)
    if [[ -n "${line}" ]]; then
        say "${line}"
    fi
}

# The average and peak of each measure, narrated; the samples and charts are
# kept in DEMO_RESOURCES_OUT if it's set.
resource_summary() {
    local line
    if [[ -z "${SAMPLER_PID}" ]]; then
        return 0
    fi
    stop_sampling
    while IFS= read -r line; do
        say "${line}"
    done < <(python3 "${RESOURCES}" summary --csv "${BURGER_WORK}/resources.csv")
    if [[ -n "${DEMO_RESOURCES_OUT:-}" ]]; then
        mkdir -p "${DEMO_RESOURCES_OUT}"
        cp "${BURGER_WORK}/resources.csv" "${BURGER_WORK}/steps.tsv" "${DEMO_RESOURCES_OUT}/"
        python3 "${RESOURCES}" chart --csv "${BURGER_WORK}/resources.csv" \
            --steps "${BURGER_WORK}/steps.tsv" --out "${DEMO_RESOURCES_OUT}" >/dev/null || true
    fi
    printf '\n'
}

# Every instance with its node (NODE INSTANCE APP NAMESPACE STATE ...), then
# why any app isn't fully running.
instances() {
    relish apps --instances 2>/dev/null
}

# Running instances of an app. $2, if given, leaves out a node by name suffix.
running() {
    instances \
        | awk -v app="$1" -v skip="${2:-}" \
            '$3 == app && $5 == "ready" && (skip == "" || $1 !~ skip "$") { n++ } END { print n + 0 }'
}

# Every burger app running: three counters, the diner and each layer.
burger_running() {
    local layer
    [[ $(running counter) -ge 3 && $(running diner) -ge 1 ]] || return 1
    for layer in ${LAYERS}; do
        [[ $(running "${layer}") -ge 1 ]] || return 1
    done
}

path_passes() {
    relish path counter --to patty >/dev/null 2>&1
}

metrics_scraped() {
    relish metrics counter 2>/dev/null \
        | awk '$1 == "http_requests_total" && $4 >= 3 { found = 1 } END { exit !found }'
}

# Whether the burger the counter serves passes a check: a Python expression
# over `b`, the burger as JSON, and `rows(layer)`, that layer's slices.
burger_is() {
    curl -fsS -m 10 -H 'Accept: application/json' "${BURGER_SENT}" 2>/dev/null \
        | python3 -c '
import json, sys
b = json.load(sys.stdin)
def rows(layer):
    return [r for r in b["layers"] if r["layer"] == layer and not r.get("missing")]
sys.exit(0 if eval(sys.argv[1]) else 1)' "$1" 2>/dev/null
}

burger_takes_orders() {
    curl -fsS -m 10 "${BURGER_SENT}/order" >/dev/null 2>&1
}

# While waiting on a rollout, note any moment the layer went missing, so the
# script can say whether the burger kept it throughout.
LOST_LAYER=0
rolled_to() {
    burger_is "len(rows('$1')) > 0" || LOST_LAYER=1
    burger_is "{r['version'] for r in rows('$1')} == {'$2'}"
}

patty_rollout_failed() {
    burger_is "len(rows('patty')) > 0" || LOST_LAYER=1
    instances | grep -q '^patty (namespace default) RolloutFailed'
}

# The patties' instance numbers, sorted, one line.
patty_instances() {
    curl -fsS -m 10 -H 'Accept: application/json' "${BURGER_SENT}" 2>/dev/null \
        | python3 -c '
import json, sys
b = json.load(sys.stdin)
print(" ".join(sorted(r["instance"] for r in b["layers"] if r["layer"] == "patty" and not r.get("missing"))))' 2>/dev/null
}

# Three patties again, and not the three there were before the kill.
PATTIES_BEFORE=""
new_patty_replaced_one() {
    local now
    now=$(patty_instances)
    [[ $(wc -w <<<"${now}") -eq 3 && "${now}" != "${PATTIES_BEFORE}" ]]
}

# The till's takings as JSON: where it runs and what its journal holds.
till_json() {
    curl -fsS -m 10 -H 'Accept: application/json' "${TILL_SENT}" 2>/dev/null
}

# Whether the till's takings pass a check: a Python expression over `t`.
till_is() {
    till_json | python3 -c '
import json, sys
t = json.load(sys.stdin)
sys.exit(0 if eval(sys.argv[1]) else 1)' "$1" 2>/dev/null
}

# One field of the till's takings, printed.
till_field() {
    till_json | python3 -c 'import json, sys; print(json.load(sys.stdin)[sys.argv[1]])' "$1" 2>/dev/null
}

# The drain's phase and each cold move's phase, one line, to tell when
# `relish drain status` has something new to show.
drain_signature() {
    relish --output json drain status "$1" 2>/dev/null | python3 -c '
import json, sys
s = json.load(sys.stdin)
print(s["phase"], " ".join(str(c.get("phase")) for c in s.get("moving_cold", [])))' 2>/dev/null
}

drain_changed_from() {
    local now
    now=$(drain_signature "$1")
    [[ -n "${now}" && "${now}" != "$2" ]]
}

# Show `relish drain status` each time the drain or its cold move reaches a
# new phase, until it says the node is drained. Fast phases can pass between
# two looks, so not every phase shows.
follow_drain() {
    local node="$1" output signature shown=0
    while :; do
        type_command "${DRAIN_STATUS}"
        output=$(relish drain status "${node}" 2>&1) || true
        printf '%s\n\n' "${output}"
        sleep 1
        shown=$((shown + 1))
        if [[ "$(head -n 1 <<<"${output}")" == "${node}: drained"* ]]; then
            return 0
        fi
        if [[ "${shown}" -ge 10 ]]; then
            say "still not drained after ${shown} looks; giving up"
            exit 1
        fi
        signature=$(drain_signature "${node}")
        # Already drained since that look: show it now.
        [[ "${signature}" == drained* ]] && continue
        wait_quietly 120 drain_changed_from "${node}" "${signature}"
    done
}

# Poll a check like wait_for, but without the narration: for a wait whose
# result the next command shows.
wait_quietly() {
    local limit="$1" start
    shift
    start=$(date +%s)
    until "$@"; do
        if [[ $(( $(date +%s) - start )) -ge "${limit}" ]]; then
            say "gave up after ${limit} s"
            exit 1
        fi
        sleep 1
    done
}

three_counters_without_node_3() {
    [[ $(running counter '-3') -ge 3 ]]
}

run_dashboard() {
    local log pid
    type_command "relish dashboard --no-open"
    log=$(mktemp)
    relish dashboard --no-open >"${log}" 2>&1 &
    pid=$!
    until grep -q 'http://' "${log}" 2>/dev/null; do
        kill -0 "${pid}" 2>/dev/null || break
        sleep 0.5
    done
    cat "${log}"
    sleep 3
    kill -INT "${pid}" 2>/dev/null || true
    wait "${pid}" 2>/dev/null || true
    printf '^C\n\n'
    rm -f "${log}"
    sleep 0.5
}

# What an AI agent sees of the same cluster (from 0.2.7): the first call, the
# findings and the chapter it reads first. The homepage's agent section has
# its own steps, so these aren't data-tour commands; jq only makes the one-line
# JSON readable for people. Without jq the tour skips this step.
agent_step() {
    if ! command -v jq >/dev/null; then
        return 0
    fi
    step_heading "Ask your agent"
    say "From 0.2.7 an AI agent asks relish the same questions and gets one line of"
    say "JSON back, within a byte budget. jq here only makes it readable for people."
    # The apps' counts come from the cluster summary, with the worst listed;
    # after the lost node every app may be running again, so the list can
    # be empty and the counts still say something.
    show "relish agent context | jq -c '.data.status.value.apps.value | {total, running, degraded, down, worst}'"
    show "relish agent diagnose | jq -c '.data.findings[] | {id, severity, title}'"
    say "The manual chapter an agent reads first, from the binary itself:"
    show "relish agent guide | jq -r '.data.sections[].heading' | head -n 8"
    resource_readout "the agent's questions"
}

say "The five-minute tour from reliaburger.com, on a real three-node laptop cluster,"
say "run by scripts/demo/tour.sh. It waits on the cluster's real state where the tour"
say "says to wait, and says how long each wait took."
if [[ -n "${RECORDING}" ]]; then
    say "This recording cuts idle time to ${IDLE_LIMIT} s, so those numbers are the real ones."
fi
if [[ -n "${SETUP_PORTS}" ]]; then
    say "Another laptop cluster holds the default ports, so this one uses${SETUP_PORTS}."
fi
printf '\n'
sleep 1

# The commands arrive on descriptor 3, so a command that reads standard input
# can't swallow the rest of the tour.
previous=""
while IFS= read -r command <&3; do
    start_sampling
    title=$(step_title "${command}" "${previous}")
    if [[ -n "${title}" ]]; then
        step_heading "${title}"
    fi
    case "${command}" in
        "curl -fsSL https://reliaburger.com/install.sh | sh -s -- --laptop")
            if [[ -n "${INSTALL_VERSION}" ]]; then
                say "Step 1 installs the published ${INSTALL_VERSION} release, then runs"
                say "\`relish setup --quickstart\`. The times on the right are real."
                if [[ -n "${RECORDING}" ]]; then
                    say "This step plays ${SETUP_SPEEDUP}× faster than it ran."
                fi
                if [[ -n "${SETUP_PORTS}" ]]; then
                    show "${command}${SETUP_PORTS}"
                else
                    show "${command}"
                fi
            elif [[ -z "${SETUP_BINARIES}" ]]; then
                say "Step 1 ran before this recording: it installs relish and runs"
                say "\`relish setup --quickstart\`. The cluster is up."
                printf '\n'
            else
                say "Step 1, the install line, installs relish and runs \`relish setup --quickstart\`."
                say "This recording runs the same setup with binaries built from this checkout."
                say "The times on the right are real."
                if [[ -n "${RECORDING}" ]]; then
                    say "This step plays ${SETUP_SPEEDUP}× faster than it ran."
                fi
                show "relish setup --quickstart --development-binaries ${SETUP_BINARIES}${SETUP_PORTS}"
            fi
            ;;
        "relish status")
            case "${previous}" in
                "relish apply burger/burger.toml")
                    wait_for "the image to arrive and all eight apps to run" 300 burger_running
                    show "${command}"
                    ;;
                *)
                    show "${command}"
                    ;;
            esac
            ;;
        "relish apps patty")
            LOST_LAYER=0
            wait_for "patty v3 to fail its health check and roll back" 180 patty_rollout_failed
            if [[ "${LOST_LAYER}" == 0 ]]; then
                say "The burger kept its v1 patty throughout."
            else
                say "The burger lost its patty for a moment during the rollout."
            fi
            show "${command}"
            ;;
        "${AGENT_TOKEN}")
            # The token goes into a variable, so the recording never shows it.
            show "${command}"
            ;;
        "${PROPOSE}")
            # The page's later commands name proposal 1, as on a fresh
            # cluster; the script reads the number the cluster gave.
            type_command "${command}"
            eval "${command}" | tee "${BURGER_WORK}/propose.json"
            PROPOSAL_ID=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["data"]["proposal"]["id"])' "${BURGER_WORK}/propose.json" 2>/dev/null)
            [[ -n "${PROPOSAL_ID}" ]] || { echo "the agent's proposal printed no number" >&2; exit 1; }
            say "Nothing has changed yet: the burger still has three patties."
            printf '\n'
            sleep 1
            ;;
        "relish proposal approve 1 --yes")
            show "relish proposal approve ${PROPOSAL_ID} --yes"
            wait_for "a double patty" 120 burger_is "len(rows('patty')) == 2"
            show "curl ${BURGER_SENT}"
            ;;
        "relish undo 1 --yes")
            show "relish undo ${PROPOSAL_ID} --yes"
            wait_for "the third patty to come back" 120 burger_is "len(rows('patty')) == 3"
            ;;
        "${BURGER_FETCH}")
            # The site publishes the demo from the tag the installer fetches,
            # so until a promotion's site change deploys, the live archive is
            # the previous release's: published, but not what this tour uses
            # (0.1.6's had no jobs.toml, and 0.2.0's ran 1,064 tasks).
            if live_burger_matches_repository; then
                show_in_work "${command}"
            else
                say "${BURGER_URL} is published with the site, and this release's"
                say "copy isn't there yet; the same directory from the repository:"
                show_in_work "cp -R examples/demo/burger ."
            fi
            ;;
        "relish batch submit burger/jobs.toml")
            # The page's later commands name manifest 1, as on a fresh
            # cluster; the script reads the number submit really printed.
            type_command "${command}"
            (cd "${BURGER_WORK}" && relish batch submit burger/jobs.toml) | tee "${BURGER_WORK}/submit.log"
            BATCH_ID=$(sed -n 's/^manifest \([0-9][0-9]*\) submitted.*/\1/p' "${BURGER_WORK}/submit.log")
            [[ -n "${BATCH_ID}" ]] || { echo "batch submit printed no manifest number" >&2; exit 1; }
            printf '\n'
            sleep 1
            ;;
        "relish batch watch 1")
            type_command "relish batch watch ${BATCH_ID}"
            # watch prints a summary a second, live; meanwhile the script
            # checks that the burger app keeps taking orders.
            relish batch watch "${BATCH_ID}" &
            WATCH_PID=$!
            while kill -0 "${WATCH_PID}" 2>/dev/null; do
                if ! burger_takes_orders; then
                    kill -TERM "${WATCH_PID}" 2>/dev/null || true
                    wait "${WATCH_PID}" 2>/dev/null || true
                    echo "burger stopped serving during the batch" >&2; exit 1
                fi
                sleep 1
            done
            wait "${WATCH_PID}"
            relish --output json batch-status "${BATCH_ID}" >"${BURGER_WORK}/summary.json"
            python3 -c 'import json,sys; s=json.load(open(sys.argv[1])); assert s["done"] and s["succeeded"]==10 and s["failed"]==0 and s["not_run"]==0, s' "${BURGER_WORK}/summary.json"
            say "All 10 tasks succeeded; the burger kept serving orders."
            resource_readout "the batch"
            printf '\n'
            sleep 1
            ;;
        "relish build burger/burger.toml" | "relish apply burger/burger.toml" \
        | "relish apply burger/cheese-v2.toml" | "relish apply burger/patty-v3.toml" \
        | "relish apply burger/triple-patty.toml" | "${PLATFORM_FETCH}" | "${POLICY_TEST}")
            show_in_work "${command}"
            ;;
        "relish jobs")
            show "${command}"
            wait_for "the counter to count the 10 patties" 60 burger_is "b['patties_cooked'] >= 10"
            show "curl ${BURGER_SENT}"
            ;;
        "relish fault kill patty --acknowledge")
            PATTIES_BEFORE=$(patty_instances)
            show "${command}"
            ;;
        "${BURGER}")
            case "${previous}" in
                "relish council status")
                    wait_for "the ingress to serve a whole burger" 120 burger_is "b['complete']"
                    show "curl ${BURGER_SENT}"
                    ;;
                "relish fault partition lettuce --from counter --duration 30s --acknowledge")
                    wait_for "the gap" 30 burger_is "not rows('lettuce')"
                    show "curl ${BURGER_SENT}"
                    wait_for "the fault to lift and the lettuce to come back" 90 burger_is "b['complete']"
                    show "curl ${BURGER_SENT}"
                    ;;
                "relish fault kill patty --acknowledge")
                    show "curl ${BURGER_SENT}"
                    wait_for "a new patty in the killed one's place" 120 new_patty_replaced_one
                    show "curl ${BURGER_SENT}"
                    ;;
                "relish apply burger/cheese-v2.toml")
                    LOST_LAYER=0
                    wait_for "the cheese to roll to v2" 180 rolled_to cheese v2
                    if [[ "${LOST_LAYER}" == 0 ]]; then
                        say "The burger kept its cheese throughout the rollout."
                    else
                        say "The burger lost its cheese for a moment during the rollout."
                    fi
                    show "curl ${BURGER_SENT}"
                    ;;
                "relish apply burger/triple-patty.toml")
                    wait_for "three patties" 120 burger_is "len(rows('patty')) == 3"
                    show "curl ${BURGER_SENT}"
                    ;;
                *)
                    show "curl ${BURGER_SENT}"
                    ;;
            esac
            ;;
        "relish apply burger/till.toml")
            show_in_work "${command}"
            wait_for "the till to ring up its first sales" 180 till_is "t['sales'] >= 5"
            ;;
        "${TILL}")
            case "${previous}" in
                "relish apply burger/till.toml")
                    show "curl ${TILL_SENT}"
                    TILL_NODE=$(till_field node)
                    [[ -n "${TILL_NODE}" ]] || { echo "the till didn't say which node it's on" >&2; exit 1; }
                    ;;
                "${DRAIN_STATUS}")
                    wait_for "the till to ring up sales on another node" 120 \
                        till_is "t['node'] != '${TILL_NODE}' and t['runs'][-1]['node'] == t['node']"
                    till_is "t['runs'][0]['node'] == '${TILL_NODE}' and t['runs'][0]['first'] == 1" \
                        || { echo "the till's journal lost the sales rung up on ${TILL_NODE}" >&2; exit 1; }
                    show "curl ${TILL_SENT}"
                    ;;
            esac
            ;;
        "${TILL_NODE_LINE}")
            show "NODE=\$(curl -s ${TILL_SENT}/node)"
            [[ "${NODE}" == "${TILL_NODE}" ]] \
                || { echo "the till said it runs on ${TILL_NODE}, then on ${NODE}" >&2; exit 1; }
            ;;
        "${DRAIN_STATUS}")
            follow_drain "${NODE}"
            ;;
        "relish inspect counter")
            wait_for "three counters on the two surviving nodes" 240 three_counters_without_node_3
            show "${command}"
            ;;
        "relish path counter --to patty")
            wait_for "the patties to reach the service map" 120 path_passes
            show "${command}"
            ;;
        "relish metrics counter")
            wait_for "a few scrapes from every replica" 120 metrics_scraped
            show "${command}"
            ;;
        "relish path counter --to patty --count 3")
            show "${command}"
            say "The counters ask the patties through the same delay; the burger shows it:"
            sleep 3
            show "curl ${BURGER_SENT}"
            ;;
        "relish dashboard")
            say "--no-open so no browser pops up in the recording; without it, relish opens"
            say "this address for you. Ctrl-C closes it; the cluster keeps running."
            run_dashboard
            ;;
        "relish wtf")
            show "${command}"
            ;;
        "relish wtf --short")
            show "${command}"
            agent_step
            ;;
        "relish local destroy --yes" | "relish uninstall" | "relish manual tour")
            # Cleanup and the pointer to the manual end the tour; the
            # recording stops before them.
            ;;
        *)
            if ! known_command "${command}"; then
                echo "scripts/demo/tour.sh doesn't know how to run: ${command}" >&2
                exit 1
            fi
            show "${command}"
            ;;
    esac
    previous="${command}"
done 3< <(tour_commands)

resource_summary
say "That's the tour. \`relish local destroy --yes\` removes the cluster,"
say "and \`relish uninstall\` removes relish itself."
say "New in 0.3.0: the same cluster on real machines. \`sudo relish netboot\` installs our"
say "appliance OS on them over the network; https://reliaburger.com/#netboot shows how."
say "New in 0.4.0: \`tls = \"acme\"\` gets an ingress host a trusted certificate, and an"
say "\`[address.NAME]\` moves one LAN address between nodes with no load balancer."
sleep 2
