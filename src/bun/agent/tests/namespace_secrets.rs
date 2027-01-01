//! Per-namespace secret keys at launch (F05 I4, #3409): a namespace opens
//! the values sealed for its own key and no others, and a value it can't
//! open fails the deploy closed.

use crate::config::app::AppSpec;
use crate::grill::mock::MockGrill;
use crate::sesame::secret::{encrypt_secret, generate_age_keypair, namespace_identities};
use crate::sesame::types::{AgeKeyScope, AgeKeypair, SecurityState};

use super::BunAgent;

const IKM: &[u8] = b"namespace-secret-test-ikm";

fn keypair(scope: AgeKeyScope) -> AgeKeypair {
    generate_age_keypair(scope, IKM, 0).unwrap().0
}

fn app_with_secret(value: &str) -> AppSpec {
    toml::from_str(&format!(
        "image = \"web:v1\"\n[env]\nDB_PASSWORD = \"{value}\"\nMODE = \"plain\"\n"
    ))
    .unwrap()
}

/// Build the launch spec for `spec` in `namespace`, with the identities a
/// node holding `state` would use there.
fn launch(
    state: &SecurityState,
    namespace: &str,
    spec: &AppSpec,
) -> Result<crate::grill::oci::OciSpec, crate::bun::BunError> {
    BunAgent::<MockGrill>::oci_spec_with_secrets(
        "web",
        namespace,
        spec,
        "web-0",
        None,
        "/sys/fs/cgroup/reliaburger/web-0",
        None,
        None,
        namespace_identities(state, namespace, IKM),
    )
}

fn env_entry(spec: &crate::grill::oci::OciSpec, name: &str) -> Option<String> {
    spec.process
        .env
        .iter()
        .find(|entry| entry.starts_with(&format!("{name}=")))
        .cloned()
}

#[test]
fn a_value_sealed_for_one_namespace_fails_closed_in_another() {
    let team_a = keypair(AgeKeyScope::Namespace("team-a".into()));
    let mut state = SecurityState {
        age_keypairs: vec![keypair(AgeKeyScope::ClusterWide), team_a.clone()],
        ..SecurityState::default()
    };
    let spec = app_with_secret(&encrypt_secret("team-a-only", &team_a.public_key).unwrap());

    let launched = launch(&state, "team-a", &spec).unwrap();
    assert_eq!(
        env_entry(&launched, "DB_PASSWORD").as_deref(),
        Some("DB_PASSWORD=team-a-only")
    );

    // team-b opens nothing before it has a key, and only its own values
    // after: either way, not team-a's.
    for team_b_has_a_key in [false, true] {
        if team_b_has_a_key {
            state
                .age_keypairs
                .push(keypair(AgeKeyScope::Namespace("team-b".into())));
        }
        let error = launch(&state, "team-b", &spec).unwrap_err();
        assert!(
            matches!(error, crate::bun::BunError::DeployFailed { .. }),
            "team-b key: {team_b_has_a_key}: {error:?}"
        );
    }
}

/// The launched spec carries the plaintext, and a retired runc intent's
/// scrubbed copy keeps only variable names (#512).
#[test]
fn a_namespace_sealed_value_launches_and_its_scrubbed_journal_copy_keeps_no_value() {
    let team_a = keypair(AgeKeyScope::Namespace("team-a".into()));
    let state = SecurityState {
        age_keypairs: vec![keypair(AgeKeyScope::ClusterWide), team_a.clone()],
        ..SecurityState::default()
    };
    let spec = app_with_secret(&encrypt_secret("db-password", &team_a.public_key).unwrap());

    let launched = launch(&state, "team-a", &spec).unwrap();

    let journal = launched.without_environment_values();
    assert!(launched.matches_journal(&journal));
    assert!(
        journal.process.env.iter().all(|entry| !entry.contains('=')),
        "the scrubbed copy keeps no value: {:?}",
        journal.process.env
    );
}

/// A value sealed with the cluster's key opens in no namespace, with or
/// without a key of its own there, and the refusal says how to seal it again.
#[test]
fn a_value_sealed_with_the_clusters_key_is_refused_and_says_to_seal_it_for_the_namespace() {
    let cluster = keypair(AgeKeyScope::ClusterWide);
    let spec = app_with_secret(&encrypt_secret("shared", &cluster.public_key).unwrap());
    let without_a_key = SecurityState {
        age_keypairs: vec![cluster.clone()],
        ..SecurityState::default()
    };
    let with_a_key = SecurityState {
        age_keypairs: vec![cluster, keypair(AgeKeyScope::Namespace("team-a".into()))],
        ..SecurityState::default()
    };

    for state in [&without_a_key, &with_a_key] {
        let error = launch(state, "team-a", &spec).unwrap_err();
        let crate::bun::BunError::DeployFailed { reason, .. } = &error else {
            panic!("{error:?}");
        };
        assert!(reason.contains("DB_PASSWORD"), "{reason}");
        assert!(
            reason.contains("relish secret pubkey --namespace team-a"),
            "{reason}"
        );
        assert!(!reason.contains("shared"), "{reason}");
    }
}
