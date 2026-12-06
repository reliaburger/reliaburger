# shellcheck shell=bash
# shellcheck disable=SC2154  # relish, evidence, home and repository are qualify-staged-install.sh's
# The staged install's root CA backup step (the soak coverage plan's chunk
# G, #2646). The quickstart writes the root CA's only key into a backup
# sealed to a fresh age identity, and prints where both are. `relish ca
# verify` must open that backup with that identity and match the root the
# cluster was built with, and must refuse another cluster's fingerprint.
# The soak's CA rotations sign with the same backup.
# shellcheck disable=SC2034  # qualify-staged-install.sh reads it
probation=true

ca_backup_step() {
    local helper paths backup identity root fingerprint row='Root CA backup and intermediate rotation'
    helper=$repository/scripts/release/soak_features/rotation.py
    if ! paths=$(python3 "$helper" printed-backup "$evidence/install.log"); then
        feature_check "$row" 'the installer prints where the backup and its identity are' FAIL \
            'no "root CA: only in ..." line in install.log'
        return 0
    fi
    backup=$(printf '%s\n' "$paths" | sed -n 1p)
    identity=$(printf '%s\n' "$paths" | sed -n 2p)
    if [ -f "$backup" ] && [ -f "$identity" ]; then
        feature_check "$row" 'the installer prints where the backup and its identity are' PASS \
            "$backup, $identity"
    else
        feature_check "$row" 'the installer prints where the backup and its identity are' FAIL \
            "printed $backup and $identity, which aren't both files"
        return 0
    fi
    # The root every node pins, from the cluster's own bundle.
    root=$(find "$home/clusters" -path '*/security/identity/root-ca.crt' -type f 2>/dev/null | head -n 1)
    if [ -z "$root" ] || ! fingerprint=$(python3 "$helper" fingerprint "$root" | head -n 1); then
        feature_check "$row" "\`relish ca verify\` opens it and matches the cluster's root" FAIL \
            "no root-ca.crt under $home/clusters"
        return 0
    fi
    if step 'verify the root CA backup' ca verify "$backup" --fingerprint "$fingerprint" --identity "$identity"; then
        feature_check "$row" "\`relish ca verify\` opens it and matches the cluster's root" PASS "$fingerprint"
    else
        feature_check "$row" "\`relish ca verify\` opens it and matches the cluster's root" FAIL \
            "refused $fingerprint"
    fi
    printf '\n$ relish ca verify %s --fingerprint sha256:000… --identity %s\n' "$backup" "$identity" \
        >> "$evidence/tour.log"
    if "$relish" ca verify "$backup" --fingerprint "sha256:$(printf '%064d' 0)" --identity "$identity" \
        >> "$evidence/tour.log" 2>&1; then
        feature_check "$row" "\`relish ca verify\` refuses another cluster's fingerprint" FAIL 'it passed'
    else
        feature_check "$row" "\`relish ca verify\` refuses another cluster's fingerprint" PASS
    fi
}

ca_backup_step
