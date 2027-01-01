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

/// Give every namespace in use with no key its key, if this node leads and
/// holds the wrapping key. Returns the namespaces that got one.
///
/// A follower does nothing, and neither does a node with no wrapping key:
/// it couldn't wrap a private key, and its cluster has no secrets to open.
pub async fn provision_namespace_keys_once(
    council: &CouncilNode,
    events: Option<&Arc<RwLock<EventStore>>>,
    node: &str,
) -> Result<Vec<String>, NamespaceKeyError> {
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
            record(events, node, &namespace).await;
            created.push(namespace);
        }
    }
    Ok(created)
}

/// Audit one namespace's late key as the cluster's own action.
async fn record(events: Option<&Arc<RwLock<EventStore>>>, node: &str, namespace: &str) {
    let Some(events) = events else {
        return;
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
        ]),
        message: format!(
            "namespace {namespace} had no secret key until now; seal its values with the new one"
        ),
    });
}

/// Look for waiting namespaces every [`NAMESPACE_KEY_INTERVAL`] until
/// `shutdown`.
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
            _ = ticker.tick() => {}
        }
        if let Err(error) = provision_namespace_keys_once(&council, events.as_ref(), &node).await {
            crate::diag!("bun: namespace secret key: {error}");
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
