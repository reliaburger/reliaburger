# shellcheck shell=bash
# The test feature's hooks (test_soak_feature_layer.py). Each one writes a
# line to $FIXTURE_LOG, so the tests can see which ran, in what order and
# with what arguments. Sourcing this file defines functions and does
# nothing else.

feature_fixture_configure() {
    echo "configure $1" >> "$FIXTURE_LOG"
    settings+=('fixture.enabled=true')
}

feature_fixture_want() {
    echo "want" >> "$FIXTURE_LOG"
    want+=(soak-fixture=3)
}

feature_fixture_applied() {
    echo "applied" >> "$FIXTURE_LOG"
}

feature_fixture_cycle() {
    echo "cycle $1" >> "$FIXTURE_LOG"
    feature_done fixture tick "cycle $1"
}

feature_fixture_plan() {
    echo "feature:fixture:tick"
}

feature_fixture_collect() {
    echo "collect $2" >> "$FIXTURE_LOG"
    echo ok > "$1/fixture.txt"
}

feature_fixture_finish() {
    echo "finish" >> "$FIXTURE_LOG"
}

feature_fixture_teardown() {
    echo "teardown" >> "$FIXTURE_LOG"
}
