# shellcheck shell=bash
# A staged-install step for test_soak_feature_layer.py only.
echo "10-first" >> "$FIXTURE_LOG"
step 'first fixture step' --version
feature_check 'First' 'relish answers' PASS
