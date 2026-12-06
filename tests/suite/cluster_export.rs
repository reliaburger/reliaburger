//! `relish cluster export` and `import`, end to end (#2108).
//!
//! Two clusters, each a one-voter council behind a real API on a loopback
//! port, with its own wrapping key and secret keys. The first holds every
//! kind the export carries: two namespaces (one with a quota and its own
//! secret key), an app of the same name in each with a sealed secret, a
//! permission, a policy and a scheduled job. Exporting it, importing into
//! the empty second cluster and exporting that gives the same export.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use age::secrecy::ExposeSecret as _;
use reliaburger::config::{Config, EnvValue};
use reliaburger::council::log_store::MemLogStore;
use reliaburger::council::network::{InMemoryRaftNetworkFactory, InMemoryRaftRouter};
use reliaburger::council::node::CouncilNode;
use reliaburger::council::state_machine::CouncilStateMachine;
use reliaburger::council::types::{CouncilConfig, CouncilNodeInfo, RaftRequest};
use reliaburger::meat::types::AppId;
use reliaburger::relish::RelishError;
use reliaburger::relish::client::BunClient;
use reliaburger::relish::cluster_export::{self, ExportError};
use reliaburger::sesame::secret;
use reliaburger::sesame::types::{AgeKeyScope, SecurityState};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

const SECRET: &str = "correct-horse-battery-staple";

/// A one-voter council with its secret keys, served on a loopback port.
struct TestCluster {
    council: Arc<CouncilNode>,
    client: BunClient,
    ikm: [u8; 32],
    shutdown: CancellationToken,
}

impl TestCluster {
    async fn start(id: u64, ikm: [u8; 32]) -> Self {
        let router = InMemoryRaftRouter::new();
        let network = InMemoryRaftNetworkFactory::new(id, router.clone());
        let node = CouncilNode::new(
            id,
            CouncilConfig {
                heartbeat_interval_ms: 50,
                election_timeout_min_ms: 150,
                election_timeout_max_ms: 400,
                snapshot_threshold: 1000,
                max_in_snapshot_log_to_keep: 500,
            },
            network,
            MemLogStore::new(),
            CouncilStateMachine::new(),
            Some(ikm),
        )
        .await
        .unwrap();
        router.register(id, &node).await;
        let members = BTreeMap::from([(
            id,
            CouncilNodeInfo::new(
                format!("127.0.0.1:93{id:02}").parse().unwrap(),
                format!("node-{id}"),
            ),
        )]);
        node.initialize(members).await.unwrap();
        let council = Arc::new(node);
        for _ in 0..80 {
            if council.is_leader().await {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let (cluster_key, _) =
            secret::generate_age_keypair(AgeKeyScope::ClusterWide, &ikm, 0).unwrap();
        council
            .write(RaftRequest::SecurityStateInit(Box::new(SecurityState {
                age_keypairs: vec![cluster_key],
                ..SecurityState::default()
            })))
            .await
            .unwrap();

        let shutdown = CancellationToken::new();
        // The leader's namespace-key loop, as `bun` runs it.
        let keys_council = Arc::clone(&council);
        let keys_shutdown = shutdown.clone();
        tokio::spawn(async move {
            while !keys_shutdown.is_cancelled() {
                reliaburger::bun::namespace_keys::provision_namespace_keys_once(
                    &keys_council,
                    None,
                    "node-1",
                )
                .await
                .ok();
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        });

        let (tx, rx) = mpsc::channel(64);
        let api = reliaburger::bun::api::router(
            tx,
            None,
            None,
            None,
            None,
            None,
            Some(Arc::clone(&council)),
            None,
            None,
            None,
            None,
            None,
            0,
            None,
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server_shutdown = shutdown.clone();
        tokio::spawn(async move {
            // No agent loop: the API only commits desired state here.
            let _rx = rx;
            axum::serve(listener, api)
                .with_graceful_shutdown(async move { server_shutdown.cancelled().await })
                .await
                .ok();
        });
        let client = BunClient::new(&format!("http://127.0.0.1:{port}"));
        for _ in 0..40 {
            if client.health().await.is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        Self {
            council,
            client,
            ikm,
            shutdown,
        }
    }

    async fn apply(&self, manifest: &str) {
        self.client
            .apply(&Config::parse(manifest).unwrap())
            .await
            .unwrap_or_else(|error| panic!("{error}\n{manifest}"));
    }

    async fn public_key(&self, namespace: Option<&str>) -> String {
        for _ in 0..200 {
            if let Ok(key) = self.client.secret_public_key(namespace).await {
                return key.public_key;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("no secret key for {namespace:?}");
    }

    /// The value the cluster stores for `app`'s `key`, opened with the
    /// cluster's own keys for that namespace.
    async fn stored_secret(&self, app: &AppId, key: &str) -> String {
        let desired = self.council.desired_state().await;
        let value = desired.apps.get(app).unwrap().env[key].as_str().to_string();
        secret::namespace_identities(&desired.security_state, &app.namespace, &self.ikm)
            .iter()
            .find_map(|identity| secret::decrypt_secret(&value, identity).ok())
            .unwrap_or_else(|| panic!("{app} {key} doesn't open with the cluster's keys"))
    }

    async fn stop(self) {
        self.shutdown.cancel();
        self.council.shutdown().await.ok();
    }
}

/// Every file of an export, by its path relative to the directory.
fn files(directory: &Path) -> BTreeMap<String, String> {
    let mut found = BTreeMap::new();
    let mut pending = vec![directory.to_path_buf()];
    while let Some(next) = pending.pop() {
        for entry in std::fs::read_dir(&next).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                pending.push(path);
            } else {
                let relative = path.strip_prefix(directory).unwrap().display().to_string();
                found.insert(relative, std::fs::read_to_string(&path).unwrap());
            }
        }
    }
    found
}

/// An export read back, with each sealed value opened by `operator`, so
/// two exports compare value for value although age seals at random.
fn opened(directory: &Path, operator: &age::x25519::Identity) -> cluster_export::LoadedExport {
    let mut loaded = cluster_export::read_export(directory).unwrap();
    for files in loaded.namespaces.values_mut() {
        for spec in files.apps.app.values_mut() {
            for value in spec.env.values_mut() {
                if value.is_encrypted() {
                    let plaintext = secret::decrypt_secret(value.as_str(), operator).unwrap();
                    *value = EnvValue::Plain(plaintext);
                }
            }
        }
    }
    loaded
}

/// Fill cluster A with every kind the export carries.
async fn fill(cluster: &TestCluster) {
    cluster
        .apply(
            "[namespace.prod]\ncpu = '8000m'\nmemory = '16Gi'\nmax_apps = 10\n\
             max_replicas = 20\nsecret_key = true\n\
             [namespace.staging]\ncpu = '2000m'\n\
             [permission.deployers]\nactions = ['deploy', 'scale']\nnamespaces = ['staging']\n\
             [policy.no-latest]\ndeny = \"app.image.endsWith(':latest')\"\n\
             message = 'pin a version'\n",
        )
        .await;
    let prod_key = cluster.public_key(Some("prod")).await;
    let cluster_key = cluster.public_key(None).await;
    let prod_secret = secret::encrypt_secret(SECRET, &prod_key).unwrap();
    let staging_secret = secret::encrypt_secret(SECRET, &cluster_key).unwrap();
    cluster
        .apply(&format!(
            "[app.web]\nimage = 'web:v1'\nnamespace = 'prod'\nreplicas = 2\n\
             [app.web.env]\nLOG_LEVEL = 'info'\nDB_PASSWORD = '{prod_secret}'\n"
        ))
        .await;
    cluster
        .apply(&format!(
            "[app.web]\nimage = 'web:v2'\nnamespace = 'staging'\n\
             [app.web.env]\nDB_PASSWORD = '{staging_secret}'\n"
        ))
        .await;
    cluster
        .apply(
            "[job.nightly]\nimage = 'report:v1'\nschedule = '0 3 * * *'\n\
             namespace = 'staging'\n",
        )
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_export_imported_into_an_empty_cluster_exports_the_same() {
    let old = TestCluster::start(1, *b"cluster-a-wrapping-material-32b!").await;
    let new = TestCluster::start(2, *b"cluster-b-wrapping-material-32b!").await;
    fill(&old).await;

    let work = tempfile::tempdir().unwrap();
    let key_path = work.path().join("export.key");
    let operator_key = cluster_export::keygen(&key_path).unwrap().public_key;
    let operator = cluster_export::read_key(&key_path).unwrap();

    // Without a key, secrets are left out and named.
    let plain_old = work.path().join("plain-old");
    let report = cluster_export::export(&old.client, &plain_old, None)
        .await
        .unwrap();
    assert_eq!(report.exported.apps, 2);
    assert_eq!(report.exported.jobs, 1);
    assert_eq!(report.exported.namespaces, 2);
    assert_eq!(report.exported.permissions, 1);
    assert_eq!(report.exported.policies, 1);
    assert_eq!(
        report.left_out[0].items,
        [
            "app prod/web env.DB_PASSWORD",
            "app staging/web env.DB_PASSWORD"
        ]
    );

    // With one, they're sealed to it, and no file holds the plaintext.
    let sealed_old = work.path().join("sealed-old");
    let report = cluster_export::export(&old.client, &sealed_old, Some(&operator_key))
        .await
        .unwrap();
    assert_eq!(report.sealed_secrets, 2);
    for (path, contents) in files(&sealed_old) {
        assert!(!contents.contains(SECRET), "{path} holds the plaintext");
    }

    // The wrong key is refused before anything reaches the new cluster.
    let wrong_path = work.path().join("wrong.key");
    cluster_export::keygen(&wrong_path).unwrap();
    let refused = cluster_export::import(&new.client, &sealed_old, Some(&wrong_path)).await;
    assert!(
        matches!(
            refused,
            Err(RelishError::ClusterExport(ExportError::WrongKey { .. }))
        ),
        "{refused:?}"
    );
    let untouched = new.council.desired_state().await;
    assert!(untouched.apps.is_empty() && untouched.namespaces.is_empty());

    let imported = cluster_export::import(&new.client, &sealed_old, Some(&key_path))
        .await
        .unwrap();
    assert_eq!(imported.secrets, 2);
    assert_eq!(imported.imported.apps, 2);

    // The new cluster holds each secret under its own keys.
    let prod_web = AppId::new("web", "prod");
    let staging_web = AppId::new("web", "staging");
    assert_eq!(new.stored_secret(&prod_web, "DB_PASSWORD").await, SECRET);
    assert_eq!(new.stored_secret(&staging_web, "DB_PASSWORD").await, SECRET);

    // Export again: byte for byte without secrets, value for value with.
    let plain_new = work.path().join("plain-new");
    cluster_export::export(&new.client, &plain_new, None)
        .await
        .unwrap();
    assert_eq!(files(&plain_old), files(&plain_new));
    let sealed_new = work.path().join("sealed-new");
    cluster_export::export(&new.client, &sealed_new, Some(&operator_key))
        .await
        .unwrap();
    let first = opened(&sealed_old, &operator);
    let second = opened(&sealed_new, &operator);
    assert_eq!(first, second);
    assert_eq!(
        first.namespaces["prod"].apps.app["web"].env["DB_PASSWORD"],
        EnvValue::Plain(SECRET.into())
    );
    // The key file stays the operator's: it never went near either cluster.
    assert!(
        !files(&sealed_new)
            .values()
            .any(|contents| contents.contains(operator.to_string().expose_secret()))
    );

    old.stop().await;
    new.stop().await;
}
