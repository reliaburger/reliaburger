# shellcheck shell=bash
# Sourced into qualify-staged-install.sh, which assigns and reads the shared
# names (SC2034, SC2154).
# shellcheck disable=SC2034,SC2154
# Soak-coverage chunk H2: the terminal UI, the web dashboard, and the manual
# and source inside the binary, each driven the way a person uses it, against
# the tour's cluster (podinfo's frontend is still running). Sourced by
# qualify-staged-install.sh; see its header for step and feature_check.

ui_helper=$repository/scripts/release/staged_ui.py

# Run COMMAND in a 40-row, 160-column pseudo-terminal, keeping what it drew in
# LOG. KEYS is a list of words: a number pauses that many seconds, anything
# else is typed, with printf's escapes (\r is Enter, \033 is Esc). A pipe gives
# script no window size, and a full-screen program draws nothing in 0 x 0. The
# status is the program's: a key typed after it quit makes the typist die of
# SIGPIPE, which says nothing about the program.
ui_terminal() {
    local log=$1 keys=$2 command="stty rows 40 cols 160; exec $3" key
    {
        for key in $keys; do
            case $key in
                [0-9]*) sleep "$key" ;;
                *) printf '%b' "$key" ;;
            esac
        done
    } | if script --version >/dev/null 2>&1; then
        PATH=$home/bin:$PATH script -qec "$command" "$log"
    else
        PATH=$home/bin:$PATH script -q "$log" bash -c "$command"
    fi
    return "${PIPESTATUS[1]}"
}

# One interactive command as a Tour row, like step's.
ui_row() { tour_rows+="| \`relish $1\` ($2) | $3 s | $4 |"$'\n'; }

"$relish" nodes -o json > "$evidence/ui-nodes.json"

# Terminal UI: five seconds on its first screen, then the apps view, back,
# the nodes view, and q until it quits.
stage='feature step: relish tui'
started=$(date +%s) ui_status=0
ui_terminal "$evidence/tui.raw" '5 a 3 q 1 n 3 q 1 q 1 q' 'relish tui' >/dev/null 2>&1 || ui_status=$?
ui_row tui 'in a terminal: a, q, n, q' $(( $(date +%s) - started )) "$ui_status"
python3 "$ui_helper" screen "$evidence/tui.raw" > "$evidence/tui.txt"
ui_missing=$(python3 "$ui_helper" missing "$evidence/tui.txt" "$evidence/ui-nodes.json" frontend)
if [ "$ui_status" = 0 ] && [ -z "$ui_missing" ]; then
    feature_check 'Terminal UI' 'relish tui shows frontend and every node, and q quits' PASS
else
    feature_check 'Terminal UI' 'relish tui shows frontend and every node, and q quits' FAIL \
        "exit $ui_status${ui_missing:+; not on screen: $ui_missing}"
fi

# Web dashboard: the printed one-use link sets the session cookie, the page
# and an apps call answer through it, and the link doesn't work twice.
stage='feature step: relish dashboard'
started=$(date +%s)
"$relish" dashboard --no-open --port 0 > "$evidence/dashboard.log" 2>&1 &
dashboard_pid=$!
dashboard_url=
for _ in $(seq 1 30); do
    dashboard_url=$(sed -n 's/^dashboard: //p' "$evidence/dashboard.log")
    if [ -n "$dashboard_url" ] || ! kill -0 "$dashboard_pid" 2>/dev/null; then break; fi
    sleep 1
done
dashboard_origin=${dashboard_url%%/_reliaburger/*}
dashboard_codes='no link printed'
if [ -n "$dashboard_url" ]; then
    jar=$evidence/dashboard.cookies
    dashboard_codes="open $(curl -sS -o /dev/null -w '%{http_code}' -c "$jar" "$dashboard_url" 2>>"$evidence/dashboard.log")"
    dashboard_codes+=", page $(curl -sS -o /dev/null -w '%{http_code}' -b "$jar" "$dashboard_origin/" 2>>"$evidence/dashboard.log")"
    dashboard_codes+=", apps $(curl -sS -o "$evidence/dashboard-apps.json" -w '%{http_code}' -b "$jar" "$dashboard_origin/v1/apps" 2>>"$evidence/dashboard.log")"
    dashboard_codes+=", reused link $(curl -sS -o /dev/null -w '%{http_code}' "$dashboard_url" 2>>"$evidence/dashboard.log")"
fi
kill "$dashboard_pid" 2>/dev/null || true
wait "$dashboard_pid" 2>/dev/null || true
ui_row 'dashboard --no-open --port 0' "$dashboard_codes" $(( $(date +%s) - started )) 0
if [ "$dashboard_codes" = 'open 303, page 200, apps 200, reused link 403' ] \
        && grep -q '"resource":"app.frontend"' "$evidence/dashboard-apps.json"; then
    feature_check 'Web dashboard' 'the printed link opens it once; the page and an apps call answer through it' PASS
else
    feature_check 'Web dashboard' 'the printed link opens it once; the page and an apps call answer through it' FAIL \
        "$dashboard_codes"
fi

# The manual: search for rollback, open the first hit, Esc and q.
stage='feature step: relish manual'
started=$(date +%s) ui_status=0
ui_terminal "$evidence/manual.raw" '2 / 0.5 rollback 1 \r 2 \033 0.5 q 0.5 q' 'relish manual' >/dev/null 2>&1 || ui_status=$?
ui_row manual 'in a terminal: / rollback, Enter, Esc, q' $(( $(date +%s) - started )) "$ui_status"
python3 "$ui_helper" screen "$evidence/manual.raw" > "$evidence/manual.txt"
if [ "$ui_status" = 0 ] && grep -q 'relish rollback' "$evidence/manual.txt"; then
    feature_check 'Manual and source inside the binary' 'relish manual searches and quits' PASS
else
    feature_check 'Manual and source inside the binary' 'relish manual searches and quits' FAIL \
        "exit $ui_status$(grep -q 'relish rollback' "$evidence/manual.txt" || echo '; no search result on screen')"
fi

# The source: the binary's own, the candidate's commit and digest, on every
# node, and searchable.
stage='feature step: relish agent source'
# Run `relish ARGS...` for its JSON, kept in FILE, as a Tour row.
ui_json() {
    local file=$1 started status=0
    shift
    started=$(date +%s)
    "$relish" "$@" > "$file" 2>>"$evidence/tour.log" || status=$?
    ui_row "$*" 'JSON kept' $(( $(date +%s) - started )) "$status"
}
ui_json "$evidence/source-version.json" agent source version -o json
ui_json "$evidence/source-grep.json" agent source grep 'read-only browser session' -o json
curl -fsSL "$base_url/candidate.json" -o "$evidence/ui-candidate.json"
source_verdict=$(python3 "$ui_helper" source "$evidence/source-version.json" \
    "$evidence/source-grep.json" "$evidence/ui-candidate.json")
feature_check 'Manual and source inside the binary' 'relish agent source is the candidate'"'"'s, on every node' \
    "${source_verdict%%:*}" "${source_verdict#*: }"
