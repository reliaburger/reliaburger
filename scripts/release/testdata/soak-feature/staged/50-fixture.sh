# shellcheck shell=bash
# A staged-install step for test_soak_feature_layer.py only. FIXTURE_VERDICT
# and FIXTURE_PROBATION pick what it reports.
echo "50-fixture" >> "$FIXTURE_LOG"
probation=${FIXTURE_PROBATION:-false}
feature_check 'Fixture' 'the fixture check' "${FIXTURE_VERDICT:-PASS}" 'a detail'
echo "50-fixture after" >> "$FIXTURE_LOG"
