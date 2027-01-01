//! Per-namespace secret keys at launch (F05 I4, #3409): a namespace opens
//! the values sealed for its own key and no others, and a value it can't
//! open fails the deploy closed.

use crate::config::app::AppSpec;
use crate::grill::mock::MockGrill;
use crate::meat::types::AppId;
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

fn git(dir: &std::path::Path, args: &[&str]) {
    let status = std::process::Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_AUTHOR_NAME", "test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .status()
        .unwrap();
    assert!(status.success(), "git {args:?}");
}

/// A GitOps repository still holding a value sealed for the cluster's key:
/// the sync applies it like any other spec, the namespace gets its own key
/// in the same write, and the node that would start the app refuses, with
/// the words that say to seal it again. Nothing opens it on the way.
#[tokio::test]
async fn a_gitops_sync_of_a_cluster_sealed_value_applies_and_the_app_refuses_to_start() {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use crate::council::log_store::MemLogStore;
    use crate::council::network::{InMemoryRaftNetworkFactory, InMemoryRaftRouter};
    use crate::council::state_machine::CouncilStateMachine;
    use crate::council::types::{CouncilConfig, CouncilNodeInfo};
    use crate::council::{CouncilNode, RaftRequest};

    let ikm: [u8; 32] = [9; 32];
    let router = InMemoryRaftRouter::new();
    let node = CouncilNode::new(
        1,
        CouncilConfig::default(),
        InMemoryRaftNetworkFactory::new(1, router.clone()),
        MemLogStore::new(),
        CouncilStateMachine::new(),
        Some(ikm),
    )
    .await
    .unwrap();
    router.register(1, &node).await;
    node.initialize(BTreeMap::from([(
        1,
        CouncilNodeInfo {
            addr: "127.0.0.1:9446".parse().unwrap(),
            name: "node-1".into(),
        },
    )]))
    .await
    .unwrap();
    crate::council::wait_until_leading(&node).await;
    let council = Arc::new(node);
    let (cluster, _) = generate_age_keypair(AgeKeyScope::ClusterWide, &ikm, 0).unwrap();
    council
        .write(RaftRequest::SecurityStateInit(Box::new(SecurityState {
            age_keypairs: vec![cluster.clone()],
            ..SecurityState::default()
        })))
        .await
        .unwrap();

    let sealed = encrypt_secret("shared", &cluster.public_key).unwrap();
    let repo = tempfile::tempdir().unwrap();
    git(repo.path(), &["init", "-q", "-b", "main"]);
    std::fs::write(
        repo.path().join("apps.toml"),
        format!(
            "[app.web]\nimage = \"web:v1\"\nnamespace = \"shop\"\n\
             [app.web.env]\nDB_PASSWORD = \"{sealed}\"\nMODE = \"plain\"\n"
        ),
    )
    .unwrap();
    git(repo.path(), &["add", "."]);
    git(repo.path(), &["commit", "-q", "-m", "initial"]);

    let shutdown = tokio_util::sync::CancellationToken::new();
    let (_webhook_tx, webhook_rx) = tokio::sync::mpsc::channel::<()>(4);
    let data_dir = tempfile::tempdir().unwrap();
    crate::lettuce::runner::spawn_gitops_sync(
        Arc::clone(&council),
        Some(crate::lettuce::types::GitOpsConfig {
            repo: repo.path().to_string_lossy().into_owned(),
            branch: "main".to_string(),
            path: "/".to_string(),
            poll_interval_secs: 1,
            require_signed_commits: false,
            trusted_signing_keys: vec![],
            webhook_secret: None,
            webhook_rate_limit: 10,
        }),
        webhook_rx,
        data_dir.path().to_path_buf(),
        shutdown.clone(),
        None,
    );
    let web = AppId::new("web", "shop");
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(60);
    while !council.desired_state().await.apps.contains_key(&web) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the sync never applied the repository's app"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    shutdown.cancel();

    // The sync applied the value as git has it, and the namespace has a
    // key of its own from that write.
    let state = council.desired_state().await;
    let stored = state.apps[&web].clone();
    assert_eq!(stored.env["DB_PASSWORD"].as_str(), sealed);
    let security = &state.security_state;
    let shop_key = security.namespace_age_keypair("shop").unwrap();
    assert_ne!(shop_key.public_key, cluster.public_key);

    // The node builds the launch spec with the namespace's identities.
    let error = BunAgent::<MockGrill>::oci_spec_with_secrets(
        "web",
        "shop",
        &stored,
        "web-0",
        None,
        "/sys/fs/cgroup/reliaburger/web-0",
        None,
        None,
        namespace_identities(security, "shop", &ikm),
    )
    .unwrap_err();
    let crate::bun::BunError::DeployFailed { reason, .. } = &error else {
        panic!("{error:?}");
    };
    assert_eq!(
        reason,
        &format!(
            "failed to decrypt secret \"DB_PASSWORD\": {}",
            crate::sesame::secret::not_sealed_for("shop")
        )
    );
    assert!(!reason.contains("shared"), "{reason}");
    council.shutdown().await.ok();
}
