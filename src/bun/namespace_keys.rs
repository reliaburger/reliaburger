//! Every namespace's own secret key (F05 I4, #3409).
//!
//! A namespace's values decrypt with its own key and no other, so a
//! namespace needs that key from the moment it exists. Raft apply has to be
//! deterministic, so the state machine can't generate one: every replica
//! would roll a different key. The proposer does it instead. On its way
//! into the log, [`CouncilNode::write`] gives a write that declares a
//! namespace, or puts the first workload in one, that namespace's key
//! ([`RaftRequest::WithNamespaceKeys`]), and both commit in one entry. The
//! `default` namespace gets its key when the cluster is initialised.
//!
//! This module is what catches up when that didn't happen: a write
//! proposed by a node that held no wrapping key, or a kind of write
//! [`RaftRequest::namespaces_named`] doesn't know. The leader looks for
//! namespaces in use with no key on a short timer and gives each one its
//! key. Until then such a namespace opens nothing: there's no falling back
//! to the cluster's key.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use tokio::sync::RwLock;
use tokio_util::sync::CancellationToken;

use crate::bun::events::{AuditEvent, EventKind, EventSeverity, EventStore};
use crate::council::{CouncilError, CouncilNode, CouncilResponse, DesiredState, RaftRequest};
use crate::sesame::secret::SecretError;
use crate::sesame::types::{AgeKeyScope, DEFAULT_NAMESPACE};

/// How often the leader looks for namespaces with no key. The check
/// borrows the local state and writes nothing when no namespace waits.
pub const NAMESPACE_KEY_INTERVAL: Duration = Duration::from_secs(5);

/// The principal audit events name for what the cluster does by itself.
pub const NAMESPACE_KEY_PRINCIPAL: &str = "system";

/// Why a namespace's key couldn't be created this time round.
#[derive(Debug, thiserror::Error)]
pub enum NamespaceKeyError {
    /// The Raft write failed.
    #[error(transparent)]
    Council(#[from] CouncilError),
    /// Generating the key failed.
    #[error(transparent)]
    Secret(#[from] SecretError),
}

/// The namespaces the cluster knows: `default`, every declared one, and
/// every one an app or a job definition lives in. In name order.
pub fn namespaces_in_use(state: &DesiredState) -> BTreeSet<String> {
    let mut in_use = BTreeSet::from([DEFAULT_NAMESPACE.to_string()]);
    in_use.extend(state.namespaces.keys().cloned());
    in_use.extend(state.apps.keys().map(|app_id| app_id.namespace.clone()));
    in_use.extend(
        state
            .task_arrays
            .jobs()
            .definitions()
            .filter_map(|(key, _)| key.split_once('/'))
            .map(|(namespace, _)| namespace.to_string()),
    );
    in_use
}

/// Namespaces in use that have no secret key, in name order.
pub fn namespaces_awaiting_a_key(state: &DesiredState) -> Vec<String> {
    namespaces_in_use(state)
        .into_iter()
        .filter(|name| !state.security_state.has_namespace_key(name))
        .collect()
}

/// How often [`wait_for_namespace_keys`] looks again.
const KEY_WAIT_RECHECK: Duration = Duration::from_millis(250);

/// What this node holds to open `namespace`'s values with, waiting up to
/// `patience` for a key that hasn't reached it yet.
///
/// For a launch that isn't on the agent loop, a job's task say. A key that
/// is missing is asked for at once ([`CouncilNode::request_security_refresh`])
/// and looked for again until it's here. A key that is here and doesn't
/// unwrap is answered straight away: waiting doesn't fix that.
pub async fn wait_for_namespace_keys(
    council: &CouncilNode,
    wrapping_ikm: &[u8],
    namespace: &str,
    patience: Duration,
) -> crate::sesame::secret::NamespaceKeys {
    use crate::sesame::secret::{NamespaceKeys, namespace_keys};

    let deadline = tokio::time::Instant::now() + patience;
    loop {
        let keys = namespace_keys(&*council.security_state().await, namespace, wrapping_ikm);
        if !matches!(keys, NamespaceKeys::Missing)
            || tokio::time::Instant::now() + KEY_WAIT_RECHECK >= deadline
        {
            return keys;
        }
        council.request_security_refresh();
        tokio::time::sleep(KEY_WAIT_RECHECK).await;
    }
}

/// Give every namespace in use with no key its key, if this node leads and
/// holds the wrapping key, then record every key this node has created
/// since the last call. Returns the namespaces the catch-up gave a key.
///
/// A follower does nothing, and neither does a node with no wrapping key:
/// it couldn't wrap a private key, and its cluster has no secrets to open.
pub async fn provision_namespace_keys_once(
    council: &CouncilNode,
    events: Option<&Arc<RwLock<EventStore>>>,
    node: &str,
) -> Result<Vec<String>, NamespaceKeyError> {
    let created = catch_up(council).await;
    for key in council.take_namespace_keys_created().await {
        record(events, node, &key).await;
    }
    created
}

/// The catch-up itself: one key for each namespace that waits.
async fn catch_up(council: &CouncilNode) -> Result<Vec<String>, NamespaceKeyError> {
    let Some(ikm) = council.wrapping_ikm().copied() else {
        return Ok(Vec::new());
    };
    // One round: the loop asks again next tick (#1393).
    if !council.is_leader().await {
        return Ok(Vec::new());
    }
    let waiting = council.read_desired(namespaces_awaiting_a_key).await;
    let mut created = Vec::new();
    for namespace in waiting {
        let scope = AgeKeyScope::Namespace(namespace.clone());
        let (keypair, _identity) = crate::sesame::secret::generate_age_keypair(scope, &ikm, 0)?;
        // The key rides on a no-op, which never refuses, and is dropped at
        // apply if the namespace got one in the meantime.
        let response = council
            .write(RaftRequest::WithNamespaceKeys {
                keys: vec![keypair.clone()],
                change: Box::new(RaftRequest::Noop),
            })
            .await?;
        if let CouncilResponse::Refused { reason } = response {
            crate::diag!("bun: namespace {namespace} secret key not created yet: {reason}");
            continue;
        }
        let adopted = council
            .security_state()
            .await
            .namespace_age_keypair(&namespace)
            .is_some_and(|active| active.public_key == keypair.public_key);
        if adopted {
            created.push(namespace);
        }
    }
    Ok(created)
}

/// Audit one namespace's first key as the cluster's own action. The node
/// that proposed the key records it, so it's recorded once, whichever way
/// the key came: with the write that first named the namespace, or from
/// the catch-up afterwards (`created` in the details says which).
async fn record(
    events: Option<&Arc<RwLock<EventStore>>>,
    node: &str,
    key: &crate::council::NamespaceKeyCreated,
) {
    let Some(events) = events else {
        return;
    };
    let namespace = key.namespace.as_str();
    let created = if key.with_namespace {
        "with the namespace"
    } else {
        "after the namespace"
    };
    let timestamp = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    events.write().await.record_audit(AuditEvent {
        timestamp,
        kind: EventKind::Secret,
        severity: EventSeverity::Info,
        action: "secret.namespace_key_created".to_string(),
        principal: NAMESPACE_KEY_PRINCIPAL.to_string(),
        principal_kind: crate::sesame::types::PrincipalKind::System,
        app: None,
        namespace: Some(namespace.to_string()),
        node: Some(node.to_string()),
        source_address: None,
        details: std::collections::BTreeMap::from([
            ("scope".to_string(), "namespace".to_string()),
            ("namespace".to_string(), namespace.to_string()),
            ("generation".to_string(), "0".to_string()),
            ("created".to_string(), created.to_string()),
        ]),
        message: format!("namespace {namespace} has its own secret key"),
    });
}

/// Record each key this node creates as it's adopted, and look for waiting
/// namespaces every [`NAMESPACE_KEY_INTERVAL`], until `shutdown`.
pub async fn run_namespace_key_loop(
    council: Arc<CouncilNode>,
    events: Option<Arc<RwLock<EventStore>>>,
    node: String,
    shutdown: CancellationToken,
) {
    let mut ticker = tokio::time::interval(NAMESPACE_KEY_INTERVAL);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = shutdown.cancelled() => return,
            Some(key) = council.next_namespace_key_created() => {
                record(events.as_ref(), &node, &key).await;
            }
            _ = ticker.tick() => {
                if let Err(error) = catch_up(&council).await {
                    crate::diag!("bun: namespace secret key: {error}");
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::meat::types::AppId;
    use crate::sesame::secret::{decrypt_secret, encrypt_secret, namespace_identities};

    const IKM: [u8; 32] = [7u8; 32];

    async fn leader_council() -> Arc<CouncilNode> {
        use std::collections::BTreeMap;

        use crate::council::log_store::MemLogStore;
        use crate::council::network::{InMemoryRaftNetworkFactory, InMemoryRaftRouter};
        use crate::council::state_machine::CouncilStateMachine;
        use crate::council::types::{CouncilConfig, CouncilNodeInfo};

        let raft_router = InMemoryRaftRouter::new();
        let network = InMemoryRaftNetworkFactory::new(1, raft_router.clone());
        let node = CouncilNode::new(
            1,
            CouncilConfig::default(),
            network,
            MemLogStore::new(),
            CouncilStateMachine::new(),
            Some(IKM),
        )
        .await
        .unwrap();
        raft_router.register(1, &node).await;
        let members = BTreeMap::from([(
            1,
            CouncilNodeInfo {
                addr: "127.0.0.1:9444".parse().unwrap(),
                name: "node-1".into(),
            },
        )]);
        node.initialize(members).await.unwrap();
        crate::council::wait_until_leading(&node).await;
        Arc::new(node)
    }

    /// A namespace as a config that says nothing about keys declares it.
    fn plain_namespace() -> crate::config::NamespaceSpec {
        toml::from_str("").unwrap()
    }

    async fn cluster_key(council: &CouncilNode) -> crate::sesame::types::AgeKeypair {
        let (cluster, _) =
            crate::sesame::secret::generate_age_keypair(AgeKeyScope::ClusterWide, &IKM, 0).unwrap();
        let security = crate::sesame::types::SecurityState {
            age_keypairs: vec![cluster.clone()],
            ..Default::default()
        };
        council
            .write(RaftRequest::SecurityStateInit(Box::new(security)))
            .await
            .unwrap();
        cluster
    }

    #[tokio::test]
    async fn a_namespace_has_its_key_as_soon_as_its_declaration_commits() {
        let council = leader_council().await;
        let cluster = cluster_key(&council).await;

        council
            .write(RaftRequest::NamespaceSpec {
                name: "shop".into(),
                spec: Box::new(plain_namespace()),
            })
            .await
            .unwrap();

        // No timer has run: the key came in the entry that made the namespace.
        let security = council.security_state().await;
        let key = security
            .namespace_age_keypair("shop")
            .expect("shop has a key the moment it exists");
        assert_eq!(key.generation, 0);
        assert_ne!(key.public_key, cluster.public_key);
    }

    #[tokio::test]
    async fn a_namespace_an_app_names_first_has_its_key_in_the_same_entry() {
        let council = leader_council().await;
        let cluster = cluster_key(&council).await;

        council
            .write(RaftRequest::AppSpec {
                app_id: AppId::new("web", "undeclared"),
                spec: Box::new(
                    toml::from_str("image = \"web:v1\"\nnamespace = \"undeclared\"\n").unwrap(),
                ),
            })
            .await
            .unwrap();

        let security = council.security_state().await;
        let key = security
            .namespace_age_keypair("undeclared")
            .expect("the namespace has a key the moment its first app commits");
        assert_ne!(key.public_key, cluster.public_key);
    }

    #[tokio::test]
    async fn a_value_sealed_for_one_namespace_never_opens_in_another_that_says_nothing_about_keys()
    {
        let council = leader_council().await;
        let cluster = cluster_key(&council).await;
        for name in ["team-a", "team-b"] {
            council
                .write(RaftRequest::NamespaceSpec {
                    name: name.into(),
                    spec: Box::new(plain_namespace()),
                })
                .await
                .unwrap();
        }
        let security = council.security_state().await;
        let team_a = security
            .namespace_age_keypair("team-a")
            .expect("team-a has a key of its own");
        let for_team_a = encrypt_secret("team-a-only", &team_a.public_key).unwrap();
        let for_the_cluster = encrypt_secret("cluster-wide", &cluster.public_key).unwrap();

        let opens = |namespace: &str, sealed: &str| {
            namespace_identities(&security, namespace, &IKM)
                .iter()
                .find_map(|id| decrypt_secret(sealed, id).ok())
        };
        assert_eq!(opens("team-a", &for_team_a).as_deref(), Some("team-a-only"));
        assert_eq!(opens("team-b", &for_team_a), None);
        for namespace in ["team-a", "team-b", "default", "never-created"] {
            assert_eq!(
                opens(namespace, &for_the_cluster),
                None,
                "the cluster's key opens nothing in {namespace}"
            );
        }
    }

    fn principal(name: &str, kind: crate::sesame::types::TokenKind) -> crate::proposal::Principal {
        crate::proposal::Principal {
            name: name.to_string(),
            principal_id: format!("token:{name}"),
            kind,
            role: crate::sesame::types::ApiRole::Deployer,
        }
    }

    /// An agent's proposal that creates the first app of a namespace: the
    /// approval names only the proposal's id, and the key still has to
    /// arrive in the entry that applies it, not from the timer.
    #[tokio::test]
    async fn a_proposal_that_first_names_a_namespace_brings_its_key_when_applied() {
        use crate::proposal::{Approval, ProposalOutcome, ProposalRequest, RequestKind};
        use crate::sesame::types::TokenKind;

        let council = leader_council().await;
        cluster_key(&council).await;
        let request = ProposalRequest {
            kind: RequestKind::Apply,
            namespace: Some("shop".to_string()),
            app: None,
            replicas: None,
            config: Some("[app.web]\nimage = \"web:1.4\"\nnamespace = \"shop\"\n".to_string()),
            of: None,
            fault: None,
            node: None,
            set: Default::default(),
            unset: Vec::new(),
            reason: "the shop needs a front end".to_string(),
            ttl_seconds: None,
            idempotency_key: None,
        };
        let proposal = crate::proposal::build::build(
            &council.desired_state().await,
            &request,
            &principal("holmes", TokenKind::Agent),
            1_000,
            crate::proposal::build::as_declared,
        )
        .unwrap();
        let created = council
            .write(RaftRequest::ProposalCreate {
                proposal: Box::new(proposal),
                observed_at_unix_ms: 1_000,
            })
            .await
            .unwrap();
        let CouncilResponse::Proposal(outcome) = created else {
            panic!("{created:?}");
        };
        let ProposalOutcome::Created { proposal } = *outcome else {
            panic!("{outcome:?}");
        };
        assert!(
            !council.security_state().await.has_namespace_key("shop"),
            "a proposal nobody approved makes no namespace"
        );

        let applied = council
            .write(RaftRequest::ProposalApply {
                id: proposal.id,
                approval: Approval::Human(principal("alice", TokenKind::Human)),
                policy_generation: 0,
                refusal: None,
                observed_at_unix_ms: 2_000,
            })
            .await
            .unwrap();

        let CouncilResponse::Proposal(outcome) = applied else {
            panic!("{applied:?}");
        };
        assert!(
            matches!(*outcome, ProposalOutcome::Applied { .. }),
            "{outcome:?}"
        );
        let state = council.desired_state().await;
        assert!(state.apps.contains_key(&AppId::new("web", "shop")));
        assert!(
            state.security_state.has_namespace_key("shop"),
            "shop has its key in the entry that applied the proposal"
        );
    }

    /// A key that arrives with its namespace is audited like one the loop
    /// makes later: once, by the node that proposed it.
    #[tokio::test]
    async fn a_key_created_with_its_namespace_is_audited_once() {
        let council = leader_council().await;
        cluster_key(&council).await;
        let events = Arc::new(RwLock::new(EventStore::new()));
        council
            .write(RaftRequest::NamespaceSpec {
                name: "shop".into(),
                spec: Box::new(plain_namespace()),
            })
            .await
            .unwrap();
        // Applying it again names the namespace again, and makes no key.
        council
            .write(RaftRequest::NamespaceSpec {
                name: "shop".into(),
                spec: Box::new(plain_namespace()),
            })
            .await
            .unwrap();

        for _ in 0..2 {
            provision_namespace_keys_once(&council, Some(&events), "node-1")
                .await
                .unwrap();
        }

        let audit = events.read().await.recent(10, None, None);
        let about_shop: Vec<_> = audit
            .iter()
            .filter(|event| event.namespace.as_deref() == Some("shop"))
            .collect();
        assert_eq!(about_shop.len(), 1, "{audit:?}");
        assert_eq!(
            about_shop[0].action.as_deref(),
            Some("secret.namespace_key_created")
        );
        assert_eq!(
            about_shop[0].principal.as_deref(),
            Some(NAMESPACE_KEY_PRINCIPAL)
        );
        assert_eq!(
            about_shop[0].details.get("created").map(String::as_str),
            Some("with the namespace")
        );
        let late: Vec<_> = audit
            .iter()
            .filter(|event| event.namespace.as_deref() == Some("default"))
            .collect();
        assert_eq!(late.len(), 1, "{audit:?}");
        assert_eq!(
            late[0].details.get("created").map(String::as_str),
            Some("after the namespace")
        );
    }

    /// Promise 10 rests on this: a council backup carries every
    /// namespace's key, so a value sealed before the backup opens in the
    /// council restored from it.
    #[tokio::test]
    async fn a_council_restored_from_a_backup_opens_what_was_sealed_before_it() {
        use crate::council::backup::{BackupConfig, BackupStore, backup_tick};
        use crate::council::recovery::{
            RecoverySource, load_recovery_state, recover_from_desired_state,
        };

        let council = leader_council().await;
        let cluster = cluster_key(&council).await;
        council
            .write(RaftRequest::NamespaceSpec {
                name: "shop".into(),
                spec: Box::new(plain_namespace()),
            })
            .await
            .unwrap();
        let shop_key = council
            .security_state()
            .await
            .namespace_age_keypair("shop")
            .unwrap()
            .public_key
            .clone();
        let sealed = encrypt_secret("db-password", &shop_key).unwrap();
        let web = AppId::new("web", "shop");
        council
            .write(RaftRequest::AppSpec {
                app_id: web.clone(),
                spec: Box::new(
                    toml::from_str(&format!(
                        "image = \"web:v1\"\nnamespace = \"shop\"\n[env]\nDB_PASSWORD = \"{sealed}\"\n"
                    ))
                    .unwrap(),
                ),
            })
            .await
            .unwrap();

        let destination = tempfile::tempdir().unwrap();
        let url = format!("file://{}", destination.path().display());
        let store = BackupStore::from_url(&url).unwrap();
        backup_tick(
            &council,
            &IKM,
            &store,
            &BackupConfig::default(),
            SystemTime::now(),
        )
        .await
        .unwrap();
        council.shutdown().await.unwrap();

        let restored_state =
            load_recovery_state(&RecoverySource::BackupUrl { url, backup: None }, Some(&IKM))
                .await
                .unwrap();
        let router = crate::council::network::InMemoryRaftRouter::new();
        let restored = recover_from_desired_state(
            2,
            crate::council::types::CouncilNodeInfo {
                addr: "127.0.0.1:9445".parse().unwrap(),
                name: "node-2".into(),
            },
            crate::council::types::CouncilConfig::default(),
            crate::council::network::InMemoryRaftNetworkFactory::new(2, router.clone()),
            crate::council::log_store::MemLogStore::new(),
            restored_state,
        )
        .await
        .unwrap();
        router.register(2, &restored).await;
        crate::council::wait_until_leading(&restored).await;

        let state = restored.desired_state().await;
        let security = &state.security_state;
        assert_eq!(
            security.namespace_age_keypair("shop").unwrap().public_key,
            shop_key
        );
        let stored = state.apps[&web].env["DB_PASSWORD"].as_str();
        assert_eq!(stored, sealed);
        assert_eq!(
            namespace_identities(security, "shop", &IKM)
                .iter()
                .find_map(|id| decrypt_secret(stored, id).ok())
                .as_deref(),
            Some("db-password")
        );
        // And still nothing else opens it.
        let cluster_id = crate::sesame::secret::unwrap_age_identity(
            security.cluster_age_keypair().unwrap(),
            &IKM,
        )
        .unwrap();
        assert_eq!(
            security.cluster_age_keypair().unwrap().public_key,
            cluster.public_key
        );
        assert!(decrypt_secret(stored, &cluster_id).is_err());
        assert!(
            namespace_identities(security, "default", &IKM)
                .iter()
                .all(|id| decrypt_secret(stored, id).is_err())
        );
    }

    /// Deleting a namespace keeps its key, so declaring the same name
    /// again opens what was sealed for it before.
    #[tokio::test]
    async fn a_namespace_deleted_and_applied_again_keeps_its_key() {
        let council = leader_council().await;
        cluster_key(&council).await;
        let declare = || RaftRequest::NamespaceSpec {
            name: "shop".into(),
            spec: Box::new(plain_namespace()),
        };
        council.write(declare()).await.unwrap();
        let before = council
            .security_state()
            .await
            .namespace_age_keypair("shop")
            .cloned()
            .unwrap();
        let sealed = encrypt_secret("db-password", &before.public_key).unwrap();

        council
            .write(RaftRequest::NamespaceDelete {
                name: "shop".into(),
            })
            .await
            .unwrap();
        assert!(
            !council
                .desired_state()
                .await
                .namespaces
                .contains_key("shop")
        );
        assert_eq!(
            council.security_state().await.namespace_age_keypair("shop"),
            Some(&before),
            "the key outlives the namespace's declaration"
        );
        council.write(declare()).await.unwrap();

        let security = council.security_state().await;
        assert_eq!(security.namespace_age_keypair("shop"), Some(&before));
        assert_eq!(
            namespace_identities(&security, "shop", &IKM)
                .iter()
                .find_map(|id| decrypt_secret(&sealed, id).ok())
                .as_deref(),
            Some("db-password")
        );
        // Only the same name: another namespace made later has another key.
        council
            .write(RaftRequest::NamespaceSpec {
                name: "shop-2".into(),
                spec: Box::new(plain_namespace()),
            })
            .await
            .unwrap();
        let security = council.security_state().await;
        assert!(
            namespace_identities(&security, "shop-2", &IKM)
                .iter()
                .all(|id| decrypt_secret(&sealed, id).is_err())
        );
    }

    fn late_key() -> crate::sesame::types::AgeKeypair {
        crate::sesame::secret::generate_age_keypair(AgeKeyScope::Namespace("late".into()), &IKM, 0)
            .unwrap()
            .0
    }

    /// What a job's task does before it opens its sealed values: the key
    /// is a moment late, and the wait finds it.
    #[tokio::test]
    async fn waiting_for_a_namespaces_key_finds_it_once_it_arrives() {
        use crate::sesame::secret::NamespaceKeys;
        let council = leader_council().await;
        cluster_key(&council).await;
        let keypair = late_key();
        let arriving = tokio::spawn({
            let council = Arc::clone(&council);
            async move {
                tokio::time::sleep(Duration::from_millis(300)).await;
                // A rotation names no namespace, so nothing made this key
                // on the way in: it arrives when this write does.
                council
                    .write(RaftRequest::RotateSecretKey {
                        scope: keypair.scope.clone(),
                        new_keypair: keypair,
                    })
                    .await
                    .unwrap();
            }
        });

        let keys = wait_for_namespace_keys(&council, &IKM, "late", Duration::from_secs(30)).await;

        arriving.await.unwrap();
        assert!(matches!(keys, NamespaceKeys::Identities(identities) if identities.len() == 1));
    }

    #[tokio::test]
    async fn waiting_for_a_key_that_never_arrives_gives_up_after_its_patience() {
        use crate::sesame::secret::NamespaceKeys;
        let council = leader_council().await;
        cluster_key(&council).await;
        let started = tokio::time::Instant::now();

        let keys =
            wait_for_namespace_keys(&council, &IKM, "late", Duration::from_millis(600)).await;

        assert!(matches!(keys, NamespaceKeys::Missing));
        assert!(
            started.elapsed() >= Duration::from_millis(250),
            "it looked more than once"
        );
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    /// A key wrapped with another master key is answered at once.
    #[tokio::test]
    async fn a_key_that_does_not_unwrap_is_not_waited_for() {
        use crate::sesame::secret::NamespaceKeys;
        let council = leader_council().await;
        cluster_key(&council).await;
        council
            .write(RaftRequest::RotateSecretKey {
                scope: AgeKeyScope::Namespace("late".into()),
                new_keypair: late_key(),
            })
            .await
            .unwrap();
        let started = tokio::time::Instant::now();

        let keys =
            wait_for_namespace_keys(&council, &[9; 32], "late", Duration::from_secs(30)).await;

        assert!(matches!(keys, NamespaceKeys::Unwrappable));
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    /// `default` exists without anyone writing it, so a cluster whose
    /// security state came without its key is the case the loop is for.
    #[tokio::test]
    async fn the_leader_gives_a_namespace_in_use_the_key_it_lacks() {
        let council = leader_council().await;
        let cluster = cluster_key(&council).await;
        let events = Arc::new(RwLock::new(EventStore::new()));
        assert!(!council.security_state().await.has_namespace_key("default"));

        let created = provision_namespace_keys_once(&council, Some(&events), "node-1")
            .await
            .unwrap();

        assert_eq!(created, ["default"]);
        let security = council.security_state().await;
        let key = security.namespace_age_keypair("default").unwrap();
        assert_eq!(key.generation, 0);
        assert_ne!(key.public_key, cluster.public_key);
        assert!(
            security.age_keypairs.iter().all(|kp| !kp.read_only),
            "a namespace's first key starts no rotation"
        );

        let audit = events.read().await.recent(10, None, None);
        assert_eq!(audit.len(), 1, "{audit:?}");
        assert_eq!(
            audit[0].action.as_deref(),
            Some("secret.namespace_key_created")
        );
        assert_eq!(audit[0].principal.as_deref(), Some(NAMESPACE_KEY_PRINCIPAL));
        assert_eq!(audit[0].namespace.as_deref(), Some("default"));
    }

    #[tokio::test]
    async fn a_namespace_with_its_key_is_left_alone() {
        let council = leader_council().await;
        cluster_key(&council).await;
        provision_namespace_keys_once(&council, None, "node-1")
            .await
            .unwrap();
        let key = council
            .security_state()
            .await
            .namespace_age_keypair("default")
            .cloned();
        let before = council.metrics().borrow().last_applied;

        let created = provision_namespace_keys_once(&council, None, "node-1")
            .await
            .unwrap();

        assert!(created.is_empty());
        assert_eq!(council.metrics().borrow().last_applied, before);
        assert_eq!(
            council
                .security_state()
                .await
                .namespace_age_keypair("default")
                .cloned(),
            key
        );
    }

    #[test]
    fn every_namespace_in_use_without_a_key_waits() {
        let mut state = DesiredState::default();
        for name in ["declared", "keyed"] {
            state.namespaces.insert(name.into(), plain_namespace());
        }
        state.apps.insert(
            AppId::new("web", "from-an-app"),
            toml::from_str("image = \"web:v1\"").unwrap(),
        );
        let (keypair, _) = crate::sesame::secret::generate_age_keypair(
            AgeKeyScope::Namespace("keyed".into()),
            &IKM,
            0,
        )
        .unwrap();
        state.security_state.age_keypairs.push(keypair);

        assert_eq!(
            namespaces_awaiting_a_key(&state),
            ["declared", "default", "from-an-app"]
        );
    }
}
