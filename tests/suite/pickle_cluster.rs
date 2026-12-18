//! Integration tests for the Pickle catalog, replication, and pull
//! paths (Stage 4 W5, L10/M2). Real axum registries on ephemeral
//! ports; real HTTP pushes and layer transfers between them.

use std::collections::BTreeSet;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use reliaburger::pickle::api::{PickleState, router};
use reliaburger::pickle::replication::{
    Peer, ReplicaClient, ReplicationConfig, replicate_manifest,
};
use reliaburger::pickle::store::{BlobStore, compute_sha256};
use reliaburger::pickle::types::{Digest, ManifestCatalog};
use tokio::sync::RwLock;
use tokio_util::sync::CancellationToken;

/// A real Pickle registry serving over HTTP.
struct Registry {
    state: PickleState,
    addr: SocketAddr,
    shutdown: CancellationToken,
    #[allow(dead_code)]
    dir: tempfile::TempDir,
}

impl Registry {
    /// Start a registry that counts every HTTP request it serves —
    /// how the pull-through tests prove "zero upstream hits".
    async fn start_counted(node_raft_id: u64) -> (Self, Arc<std::sync::atomic::AtomicUsize>) {
        let registry = Self::start(node_raft_id, false).await;
        // Re-serve on a fresh port with a counting layer.
        let counter = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counting = counter.clone();
        let app = router(registry.state.clone()).layer(axum::middleware::from_fn(
            move |req: axum::extract::Request, next: axum::middleware::Next| {
                let counting = counting.clone();
                async move {
                    counting.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    next.run(req).await
                }
            },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let serve_shutdown = registry.shutdown.clone();
        tokio::spawn(async move {
            axum::serve(listener, app)
                .with_graceful_shutdown(async move { serve_shutdown.cancelled().await })
                .await
                .ok();
        });
        let mut registry = registry;
        registry.addr = addr;
        (registry, counter)
    }

    async fn start(node_raft_id: u64, persist: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let persist_path = persist.then(|| dir.path().join("catalog.json"));
        let catalog = match &persist_path {
            Some(path) => ManifestCatalog::load_from(path).unwrap(),
            None => ManifestCatalog::default(),
        };
        let state = PickleState {
            store: Arc::new(BlobStore::new(dir.path().join("blobs"))),
            catalog: Arc::new(RwLock::new(catalog)),
            node_raft_id,
            council: None,
            forwarder: None,
            test_leases: Default::default(),
            repository_writers: Default::default(),
            persist_path,
            auth: None,
            require_read_auth: false,
            allow_unauthenticated_bootstrap: true,
            quota: reliaburger::pickle::registry_auth::QuotaConfig::default(),
            sessions: reliaburger::pickle::registry_auth::UploadSessions::new(
                reliaburger::pickle::registry_auth::DEFAULT_UPLOAD_TTL,
            ),
        };

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let shutdown = CancellationToken::new();
        let app = router(state.clone()).layer(axum::Extension(ReplicaClient(
            reliaburger::cluster::ClusterHttp::plaintext_with_client(reqwest::Client::new()),
        )));
        let serve_shutdown = shutdown.clone();
        tokio::spawn(async move {
            axum::serve(listener, app)
                .with_graceful_shutdown(async move { serve_shutdown.cancelled().await })
                .await
                .ok();
        });

        Self {
            state,
            addr,
            shutdown,
            dir,
        }
    }

    fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }
}

impl Drop for Registry {
    fn drop(&mut self) {
        self.shutdown.cancel();
    }
}

/// Push a one-layer image over the wire: monolithic blob uploads for
/// config + layer, then a manifest PUT — the same flow docker uses.
async fn push_test_image(base_url: &str, repo: &str, tag: &str) -> (Digest, Digest) {
    let client = reqwest::Client::new();

    let config_bytes = br#"{"architecture":"arm64"}"#.to_vec();
    // Layer content varies by repo so distinct images get distinct
    // digests (and therefore distinct manifest digests).
    let layer_bytes = format!("layer-bytes-for-test-{repo}").into_bytes();
    let config_size = config_bytes.len();
    let layer_size = layer_bytes.len();
    let config_digest = compute_sha256(&config_bytes);
    let layer_digest = compute_sha256(&layer_bytes);

    for (digest, bytes) in [(&config_digest, config_bytes), (&layer_digest, layer_bytes)] {
        let response = client
            .post(format!(
                "{base_url}/v2/{repo}/blobs/uploads/?digest={digest}",
                digest = digest.as_str()
            ))
            .body(bytes)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), 201, "blob upload failed");
    }

    let manifest = serde_json::json!({
        "schemaVersion": 2,
        "mediaType": "application/vnd.oci.image.manifest.v1+json",
        "config": {
            "mediaType": "application/vnd.oci.image.config.v1+json",
            "digest": config_digest.as_str(),
            "size": config_size,
        },
        "layers": [{
            "mediaType": "application/vnd.oci.image.layer.v1.tar+gzip",
            "digest": layer_digest.as_str(),
            "size": layer_size,
        }],
    });
    let response = client
        .put(format!("{base_url}/v2/{repo}/manifests/{tag}"))
        .body(manifest.to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 201, "manifest put failed");

    (config_digest, layer_digest)
}

#[tokio::test]
async fn identical_wire_pushes_keep_independent_repository_metadata() {
    let registry = Registry::start(42, true).await;
    let base = registry.base_url();
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .no_proxy()
        .build()
        .unwrap();
    let image = reliaburger::testkit::oci::build_synthetic_image("shared");
    for repository in ["production/app", "team-copy/app"] {
        reliaburger::testkit::oci::push_image(&client, &base, repository, "latest", &image)
            .await
            .unwrap();
    }
    let mut recovered =
        ManifestCatalog::load_from(registry.state.persist_path.as_ref().unwrap()).unwrap();
    assert_eq!(recovered.manifests.len(), 2);
    for repository in ["production/app", "team-copy/app"] {
        assert_eq!(
            recovered
                .get_manifest_by_tag(repository, "latest")
                .unwrap()
                .repository,
            repository
        );
    }
    recovered.apply_delete_tag(&reliaburger::pickle::types::DeleteTag {
        repository: "team-copy/app".into(),
        tag: "latest".into(),
        deleted_at_unix_ms: 1,
    });
    *registry.state.catalog.write().await = recovered;
    let retained =
        reliaburger::testkit::oci::fetch_manifest(&client, &base, "production/app", "latest")
            .await
            .unwrap();
    assert_eq!(
        reliaburger::testkit::oci::sha256_digest(&retained),
        image.manifest_digest
    );
    assert_eq!(
        client
            .get(format!("{base}/v2/team-copy/app/manifests/latest"))
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::NOT_FOUND
    );
}

/// L10: pushes must record the pushing node's real raft id as the
/// holder — not the hardcoded `{0}` they used to.
#[tokio::test]
async fn push_records_real_holder_id() {
    let registry = Registry::start(42, false).await;
    let (config_digest, layer_digest) = push_test_image(&registry.base_url(), "web", "v1").await;

    let catalog = registry.state.catalog.read().await;
    assert_eq!(
        catalog.layer_holders(config_digest.as_str()),
        BTreeSet::from([42])
    );
    assert_eq!(
        catalog.layer_holders(layer_digest.as_str()),
        BTreeSet::from([42])
    );
}

/// REG8: a multi-segment `team/app` repository pushes and pulls end to
/// end through the full route path — blobs, manifest PUT, manifest GET
/// and tag list all recover the two-segment name.
#[tokio::test]
async fn multi_segment_repository_pushes_and_pulls() {
    let registry = Registry::start(9, false).await;
    let base = registry.base_url();
    let (_config_digest, layer_digest) = push_test_image(&base, "team/app", "v1").await;

    let client = reqwest::Client::new();

    // Manifest GET by tag resolves the two-segment name.
    let resp = client
        .get(format!("{base}/v2/team/app/manifests/v1"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200, "manifest get for team/app");

    // The layer blob is retrievable under the multi-segment path.
    let resp = client
        .get(format!(
            "{base}/v2/team/app/blobs/{}",
            layer_digest.as_str()
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200, "blob get for team/app");

    // Tag list reports v1 for the two-segment repository.
    let resp = client
        .get(format!("{base}/v2/team/app/tags/list"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["name"], "team/app");
    assert_eq!(body["tags"], serde_json::json!(["v1"]));
}

/// L10: the catalog must survive a restart (it used to be `default()`
/// on every boot).
#[tokio::test]
async fn catalog_survives_restart() {
    let dir = tempfile::tempdir().unwrap();
    let persist_path = dir.path().join("catalog.json");

    // First "boot": push an image, catalog persists on commit.
    {
        let state = PickleState {
            store: Arc::new(BlobStore::new(dir.path().join("blobs"))),
            catalog: Arc::new(RwLock::new(ManifestCatalog::default())),
            node_raft_id: 7,
            council: None,
            forwarder: None,
            test_leases: Default::default(),
            repository_writers: Default::default(),
            persist_path: Some(persist_path.clone()),
            auth: None,
            require_read_auth: false,
            allow_unauthenticated_bootstrap: true,
            quota: reliaburger::pickle::registry_auth::QuotaConfig::default(),
            sessions: reliaburger::pickle::registry_auth::UploadSessions::new(
                reliaburger::pickle::registry_auth::DEFAULT_UPLOAD_TTL,
            ),
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let shutdown = CancellationToken::new();
        let app = router(state);
        let serve_shutdown = shutdown.clone();
        let server = tokio::spawn(async move {
            axum::serve(listener, app)
                .with_graceful_shutdown(async move { serve_shutdown.cancelled().await })
                .await
                .ok();
        });
        push_test_image(&format!("http://{addr}"), "keeper", "v1").await;
        shutdown.cancel();
        let _ = server.await;
    }

    // Second "boot": load from disk; the manifest is still there.
    let reloaded = ManifestCatalog::load_from(&persist_path).unwrap();
    assert!(
        reloaded.get_manifest_by_tag("keeper", "v1").is_some(),
        "manifest lost across restart"
    );
}

/// L10: the leader-driven replication path copies layers to a peer
/// registry over real HTTP.
#[tokio::test]
async fn replication_copies_layers_to_peer() {
    let source = Registry::start(1, false).await;
    let target = Registry::start(2, false).await;

    push_test_image(&source.base_url(), "app", "v2").await;
    let manifest = {
        let catalog = source.state.catalog.read().await;
        catalog.get_manifest_by_tag("app", "v2").unwrap().clone()
    };

    let peers = vec![Peer {
        node_id: 2,
        base_url: target.base_url(),
    }];
    let config = ReplicationConfig {
        redundancy: 2,
        peer_timeout: Duration::from_secs(5),
    };
    let client = reqwest::Client::new();
    let result = replicate_manifest(&manifest, &source.state.store, &peers, &config, &client)
        .await
        .unwrap();

    assert_eq!(result.successful_nodes, BTreeSet::from([2]));
    for digest in manifest.referenced_digests() {
        assert!(
            target.state.store.has_blob(digest),
            "peer missing replicated blob {digest}"
        );
    }
}

/// L10: a node that lacks an image's layers pulls them from a holder
/// peer before deploy.
#[tokio::test]
async fn pull_fetches_missing_layers_from_peer() {
    use reliaburger::pickle::pull::{
        PeerTransferLimits, image_available_locally, pull_manifest_layers,
    };

    let holder = Registry::start(1, false).await;
    push_test_image(&holder.base_url(), "shared", "v3").await;
    let catalog = holder.state.catalog.read().await.clone();
    let manifest = catalog.get_manifest_by_tag("shared", "v3").unwrap().clone();

    // The "deploying node": empty local store.
    let local_dir = tempfile::tempdir().unwrap();
    let local_store = BlobStore::new(local_dir.path());
    assert!(!image_available_locally("shared", "v3", &catalog, &local_store).unwrap());

    let peers = vec![Peer {
        node_id: 1,
        base_url: holder.base_url(),
    }];
    // Everything the tag pins, the manifest's own blob included (REG1).
    let digests: Vec<Digest> = manifest.referenced_digests().into_iter().cloned().collect();
    pull_manifest_layers(
        &digests,
        "shared",
        &catalog,
        &peers,
        &local_store,
        &reqwest::Client::new(),
        PeerTransferLimits::default(),
    )
    .await
    .unwrap();

    assert!(image_available_locally("shared", "v3", &catalog, &local_store).unwrap());
}

/// Roadmap (Phase 12): an under-replicated image auto-heals when a new
/// node joins — one heal tick replicates it and records the holder.
#[tokio::test]
async fn heal_tick_replicates_to_new_peer() {
    use reliaburger::pickle::replication::heal_tick;

    // Node 1 pushed an image; it is the sole holder.
    let leader = Registry::start(1, false).await;
    push_test_image(&leader.base_url(), "app", "v1").await;
    let catalog = leader.state.catalog.read().await.clone();

    // Node 2 joins, empty.
    let joiner = Registry::start(2, false).await;
    // Independent standalone fixtures receive the committed metadata explicitly.
    *joiner.state.catalog.write().await = catalog.clone();
    let peers = vec![
        Peer {
            node_id: 1,
            base_url: leader.base_url(),
        },
        Peer {
            node_id: 2,
            base_url: joiner.base_url(),
        },
    ];

    let outcome = heal_tick(
        &catalog,
        &leader.state,
        &peers,
        &BTreeSet::from([1, 2]),
        2,
        10,
        &reqwest::Client::new(),
    )
    .await;

    assert!(
        outcome.errors.is_empty(),
        "heal errors: {:?}",
        outcome.errors
    );
    assert_eq!(outcome.confirmed_images.len(), 1);
    for digest in catalog
        .get_manifest_by_tag("app", "v1")
        .unwrap()
        .referenced_digests()
    {
        assert_eq!(
            joiner
                .state
                .catalog
                .read()
                .await
                .layer_holders(digest.as_str()),
            BTreeSet::from([1, 2])
        );
    }

    let manifest = catalog.get_manifest_by_tag("app", "v1").unwrap().clone();
    for digest in manifest.referenced_digests() {
        assert!(
            joiner.state.store.has_blob(digest),
            "joiner missing healed blob {digest}"
        );
    }
}

/// Phase 12 B5: when the leader is the only node that can take another
/// copy, it pulls the blobs it lacks from a holder and records itself as a
/// new holder.
#[tokio::test]
async fn heal_tick_copies_to_the_leader_when_no_follower_can_take_it() {
    use reliaburger::pickle::replication::heal_tick;

    // The image lives only on node 2; the leader (node 1) lacks it.
    let holder = Registry::start(2, false).await;
    push_test_image(&holder.base_url(), "remote", "v1").await;
    let catalog = holder.state.catalog.read().await.clone();

    let leader = Registry::start(1, false).await;
    *leader.state.catalog.write().await = catalog.clone();
    let leader_store = leader.state.store.clone();
    let peers = vec![
        Peer {
            node_id: 1,
            base_url: leader.base_url(),
        },
        Peer {
            node_id: 2,
            base_url: holder.base_url(),
        },
    ];

    let outcome = heal_tick(
        &catalog,
        &leader.state,
        &peers,
        &BTreeSet::from([1, 2]),
        2,
        10,
        &reqwest::Client::new(),
    )
    .await;

    assert!(
        outcome.errors.is_empty(),
        "heal errors: {:?}",
        outcome.errors
    );

    // The leader pulled every blob locally, the manifest's own included…
    let manifest = catalog.get_manifest_by_tag("remote", "v1").unwrap().clone();
    for digest in manifest.referenced_digests() {
        assert!(
            leader_store.has_blob(digest),
            "leader missing pulled blob {digest}"
        );
    }

    // The receiving leader publishes itself after verifying all bytes.
    assert_eq!(outcome.confirmed_images.len(), 1);
    for digest in manifest.referenced_digests() {
        assert_eq!(
            leader
                .state
                .catalog
                .read()
                .await
                .layer_holders(digest.as_str()),
            BTreeSet::from([1, 2])
        );
    }
}

/// #697: heal never relays through the leader. Node 2 holds the image,
/// node 3 is the chosen target, and node 3 copies straight from node 2;
/// the leader (node 1) neither stores nor serves a byte of it.
#[tokio::test]
async fn heal_copies_from_holder_to_target_without_the_leader() {
    use reliaburger::pickle::replication::heal_tick;

    let holder = Registry::start(2, false).await;
    push_test_image(&holder.base_url(), "direct", "v1").await;
    let catalog = holder.state.catalog.read().await.clone();
    let (leader, leader_hits) = Registry::start_counted(1).await;
    *leader.state.catalog.write().await = catalog.clone();
    let target = Registry::start(3, false).await;
    // Independent standalone fixtures receive the committed metadata explicitly.
    *target.state.catalog.write().await = catalog.clone();
    let peers = vec![
        Peer {
            node_id: 1,
            base_url: leader.base_url(),
        },
        Peer {
            node_id: 2,
            base_url: holder.base_url(),
        },
        Peer {
            node_id: 3,
            base_url: target.base_url(),
        },
    ];

    let outcome = heal_tick(
        &catalog,
        &leader.state,
        &peers,
        &BTreeSet::from([1, 2, 3]),
        2,
        10,
        &reqwest::Client::new(),
    )
    .await;

    assert!(
        outcome.errors.is_empty(),
        "heal errors: {:?}",
        outcome.errors
    );
    assert_eq!(outcome.confirmed_images.len(), 1);
    let manifest = catalog.get_manifest_by_tag("direct", "v1").unwrap().clone();
    for digest in manifest.referenced_digests() {
        assert!(
            target.state.store.has_blob(digest),
            "target missing {digest}"
        );
        assert!(
            !leader.state.store.has_blob(digest),
            "the leader must not relay {digest}"
        );
        assert_eq!(
            target
                .state
                .catalog
                .read()
                .await
                .layer_holders(digest.as_str()),
            BTreeSet::from([2, 3])
        );
    }
    assert_eq!(
        leader_hits.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "nothing may fetch through the leader's registry"
    );
}

/// #697: after node 2 (a recorded holder) dies, heal counts only live
/// holders and copies the image to node 3 from the survivor.
#[tokio::test]
async fn heal_restores_redundancy_after_a_holder_dies() {
    use reliaburger::pickle::replication::heal_tick;

    let survivor = Registry::start(1, false).await;
    push_test_image(&survivor.base_url(), "survives", "v1").await;
    let mut catalog = survivor.state.catalog.read().await.clone();
    // Heal had already copied it to node 2, which has since died.
    let manifest = catalog
        .get_manifest_by_tag("survives", "v1")
        .unwrap()
        .clone();
    assert!(catalog.add_manifest_holder("survives", &manifest.digest, 2));
    let replacement = Registry::start(3, false).await;
    *replacement.state.catalog.write().await = catalog.clone();
    let peers = vec![
        Peer {
            node_id: 1,
            base_url: survivor.base_url(),
        },
        Peer {
            node_id: 3,
            base_url: replacement.base_url(),
        },
    ];

    let outcome = heal_tick(
        &catalog,
        &survivor.state,
        &peers,
        &BTreeSet::from([1, 3]),
        2,
        10,
        &reqwest::Client::new(),
    )
    .await;

    assert!(
        outcome.errors.is_empty(),
        "heal errors: {:?}",
        outcome.errors
    );
    for digest in manifest.referenced_digests() {
        assert!(replacement.state.store.has_blob(digest));
    }
}

// ---------------------------------------------------------------------------
// P2P parallel pulls (Phase 12 C2)
// ---------------------------------------------------------------------------

/// Build a manifest over the given blob digests and record it in a
/// catalog with the given holders. Returns (manifest, catalog).
///
/// The pseudo-manifest's own blob is the repository name's bytes —
/// holder registries must also store those (see
/// [`write_manifest_blob`]) now that the manifest blob is part of
/// reachability (REG1).
fn manifest_with_holders(
    repo: &str,
    config_digest: &Digest,
    layer_digests: &[Digest],
    layer_sizes: &[u64],
    holders: &[u64],
) -> (reliaburger::pickle::types::ImageManifest, ManifestCatalog) {
    use reliaburger::pickle::types::{ImageManifest, LayerDescriptor, ManifestCommit};

    let manifest = ImageManifest {
        digest: compute_sha256(repo.as_bytes()),
        config: LayerDescriptor {
            digest: config_digest.clone(),
            size: 24,
            media_type: "application/vnd.oci.image.config.v1+json".to_string(),
            platform: None,
        },
        layers: layer_digests
            .iter()
            .zip(layer_sizes)
            .map(|(d, size)| LayerDescriptor {
                digest: d.clone(),
                size: *size,
                media_type: "application/vnd.oci.image.layer.v1.tar+gzip".to_string(),
                platform: None,
            })
            .collect(),
        repository: repo.to_string(),
        tags: std::iter::once("v1".to_string()).collect(),
        total_size: layer_sizes.iter().sum(),
        pushed_at: std::time::SystemTime::UNIX_EPOCH,
        pushed_by: holders.first().copied().unwrap_or(1),
        signature: None,
    };
    let mut catalog = ManifestCatalog::default();
    catalog.apply_manifest_commit(&ManifestCommit {
        observed_gc_generation: 0,
        manifest: manifest.clone(),
        tag: "v1".to_string(),
        holder_nodes: holders.iter().copied().collect(),
    });
    (manifest, catalog)
}

/// Store the pseudo-manifest blob (`repo` bytes) on a holder registry,
/// matching the digest `manifest_with_holders` records.
fn write_manifest_blob(registry: &Registry, repo: &str) {
    registry
        .state
        .store
        .write_blob(repo.as_bytes(), &compute_sha256(repo.as_bytes()))
        .unwrap();
}

fn cluster_source_for(registry: &Registry) -> reliaburger::pickle::p2p::ClusterSource {
    reliaburger::pickle::p2p::ClusterSource {
        state: registry.state.clone(),
        members: None,
        registry_port: 0,
        peer_scheme: "http".to_string(),
        concurrency: 4,
        client: reliaburger::cluster::ClusterHttp::plaintext_with_client(reqwest::Client::new()),
        upstream: None,
        pull_through: true,
        cache_recheck_secs: 3600,
        fill_locks: Default::default(),
    }
}

/// A cluster source whose pull-through cache points at `upstream_host`
/// (an in-process registry standing in for Docker Hub).
fn cluster_source_with_upstream(registry: &Registry) -> reliaburger::pickle::p2p::ClusterSource {
    let mut source = cluster_source_for(registry);
    source.upstream = Some(Arc::new(
        reliaburger::pickle::upstream::OciUpstream::insecure_http(Default::default()),
    ));
    source
}

/// A deterministic five-layer image pulls from a peer in parallel and every
/// blob lands locally. Throughput belongs in Criterion, not a correctness
/// assertion whose result depends on the host running `cargo test`.
#[tokio::test]
async fn p2p_pull_fetches_all_layers_in_parallel() {
    let holder = Registry::start(1, false).await;
    let mut layer_digests = Vec::new();
    let config_bytes = br#"{"architecture":"arm64"}"#.to_vec();
    let config_digest = compute_sha256(&config_bytes);
    holder
        .state
        .store
        .write_blob(&config_bytes, &config_digest)
        .unwrap();
    for byte in 0..5u8 {
        let bytes = vec![byte; 64 * 1024];
        let digest = compute_sha256(&bytes);
        holder.state.store.write_blob(&bytes, &digest).unwrap();
        layer_digests.push(digest);
    }
    let (_, catalog) = manifest_with_holders(
        "multilayer",
        &config_digest,
        &layer_digests,
        &[64 * 1024; 5],
        &[1],
    );
    write_manifest_blob(&holder, "multilayer");

    // Node 3 pulls it via the cluster source.
    let puller = Registry::start(3, false).await;
    *puller.state.catalog.write().await = catalog;
    let source = cluster_source_for(&puller);
    let peers = vec![Peer {
        node_id: 1,
        base_url: holder.base_url(),
    }];

    let paths = source
        .ensure_image_local_with_peers("multilayer", "v1", &peers)
        .await
        .unwrap()
        .expect("catalog should know the image");
    assert_eq!(paths.layers.len(), 5);
    // The runtime re-hashes the config blob against this digest before it
    // trusts the image's entrypoint and user, so it must be the full value.
    assert_eq!(
        reliaburger::pickle::store::compute_sha256(&std::fs::read(&paths.config).unwrap()).as_str(),
        paths.config_digest
    );
    for digest in &layer_digests {
        assert!(puller.state.store.has_blob(digest), "missing {digest}");
    }
}

/// C2: with two holders, the plan spreads fetches across both, and the
/// pull completes.
#[tokio::test]
async fn p2p_pull_spreads_across_holders() {
    use reliaburger::pickle::p2p::plan_downloads;
    use std::collections::HashSet;

    let holder_a = Registry::start(1, false).await;
    let holder_b = Registry::start(2, false).await;

    let config_bytes = br#"{"architecture":"arm64"}"#.to_vec();
    let config_digest = compute_sha256(&config_bytes);
    let mut layer_digests = Vec::new();
    for i in 0..4u8 {
        let bytes = vec![i; 4096];
        let digest = compute_sha256(&bytes);
        for registry in [&holder_a, &holder_b] {
            registry.state.store.write_blob(&bytes, &digest).unwrap();
        }
        layer_digests.push(digest);
    }
    for registry in [&holder_a, &holder_b] {
        registry
            .state
            .store
            .write_blob(&config_bytes, &config_digest)
            .unwrap();
    }
    let (manifest, catalog) = manifest_with_holders(
        "spread",
        &config_digest,
        &layer_digests,
        &[4096; 4],
        &[1, 2],
    );
    write_manifest_blob(&holder_a, "spread");
    write_manifest_blob(&holder_b, "spread");

    let puller = Registry::start(3, false).await;
    *puller.state.catalog.write().await = catalog.clone();
    let peers = vec![
        Peer {
            node_id: 1,
            base_url: holder_a.base_url(),
        },
        Peer {
            node_id: 2,
            base_url: holder_b.base_url(),
        },
    ];

    // The plan uses both sources…
    let digests: Vec<Digest> = manifest.all_digests().into_iter().cloned().collect();
    let plan = plan_downloads(&digests, &HashSet::new(), &catalog, &peers, 3);
    let used: HashSet<u64> = plan.fetches.iter().map(|f| f.peer.node_id).collect();
    assert_eq!(used, [1u64, 2].into_iter().collect());

    // …and the pull completes.
    let source = cluster_source_for(&puller);
    source
        .ensure_image_local_with_peers("spread", "v1", &peers)
        .await
        .unwrap()
        .expect("catalog should know the image");
    for digest in &layer_digests {
        assert!(puller.state.store.has_blob(digest));
    }
}

/// C2: a fetch that fails against its planned peer retries against an
/// alternate holder and succeeds.
#[tokio::test]
async fn p2p_pull_retries_alternate_holder() {
    // A dead peer: bind, take the port, drop the listener.
    let dead_port = {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        listener.local_addr().unwrap().port()
    };

    let real = Registry::start(2, false).await;
    let config_bytes = br#"{"architecture":"arm64"}"#.to_vec();
    let config_digest = compute_sha256(&config_bytes);
    let layer_bytes = vec![7u8; 4096];
    let layer_digest = compute_sha256(&layer_bytes);
    real.state
        .store
        .write_blob(&config_bytes, &config_digest)
        .unwrap();
    real.state
        .store
        .write_blob(&layer_bytes, &layer_digest)
        .unwrap();

    // Catalog claims both node 1 (dead) and node 2 hold everything.
    let (_, catalog) = manifest_with_holders(
        "flaky",
        &config_digest,
        std::slice::from_ref(&layer_digest),
        &[4096],
        &[1, 2],
    );
    write_manifest_blob(&real, "flaky");

    let puller = Registry::start(3, false).await;
    *puller.state.catalog.write().await = catalog;
    let source = cluster_source_for(&puller);
    let peers = vec![
        Peer {
            node_id: 1,
            base_url: format!("http://127.0.0.1:{dead_port}"),
        },
        Peer {
            node_id: 2,
            base_url: real.base_url(),
        },
    ];

    source
        .ensure_image_local_with_peers("flaky", "v1", &peers)
        .await
        .unwrap()
        .expect("catalog should know the image");
    assert!(puller.state.store.has_blob(&layer_digest));
}

/// C2: when every holder is unreachable, the pull fails — it must NOT
/// fall back silently (the caller decides).
#[tokio::test]
async fn p2p_pull_fails_when_all_holders_unreachable() {
    let dead_port = {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        listener.local_addr().unwrap().port()
    };

    let config_bytes = br#"{"architecture":"arm64"}"#.to_vec();
    let config_digest = compute_sha256(&config_bytes);
    let layer_digest = compute_sha256(b"unreachable-layer");
    let (_, catalog) = manifest_with_holders("lost", &config_digest, &[layer_digest], &[17], &[1]);

    let puller = Registry::start(3, false).await;
    *puller.state.catalog.write().await = catalog;
    let source = cluster_source_for(&puller);
    let peers = vec![Peer {
        node_id: 1,
        base_url: format!("http://127.0.0.1:{dead_port}"),
    }];

    let result = source
        .ensure_image_local_with_peers("lost", "v1", &peers)
        .await;
    assert!(result.is_err(), "expected failure, got {result:?}");
}

/// #697: when gossip offers no node that holds a blob the image needs, the
/// image is Lost, and the pull says so instead of a generic failure.
#[tokio::test]
async fn pulling_a_lost_image_says_to_re_push_it() {
    let config_digest = compute_sha256(br#"{"architecture":"arm64"}"#);
    let layer_digest = compute_sha256(b"layer-only-a-dead-node-had");
    // Node 1 held everything and is gone: it isn't among the live peers.
    let (_, catalog) = manifest_with_holders("gone", &config_digest, &[layer_digest], &[17], &[1]);
    let puller = Registry::start(3, false).await;
    *puller.state.catalog.write().await = catalog;
    let source = cluster_source_for(&puller);

    let error = source
        .ensure_image_local_with_peers("gone", "v1", &[])
        .await
        .unwrap_err();

    assert!(
        matches!(
            error,
            reliaburger::pickle::types::PickleError::ImageLost { .. }
        ),
        "{error}"
    );
    let message = error.to_string();
    assert!(
        message.contains("lost") && message.contains("re-push it"),
        "{message}"
    );
}

/// C2: a catalog miss returns `None` — the caller falls through to the
/// external registry path.
#[tokio::test]
async fn p2p_catalog_miss_returns_none() {
    let puller = Registry::start(3, false).await;
    let source = cluster_source_for(&puller);

    let result = source
        .ensure_image_local_with_peers("unknown", "v1", &[])
        .await
        .unwrap();
    assert!(result.is_none());
}

// ---------------------------------------------------------------------------
// Pull-through cache (Phase 12 D2)
// ---------------------------------------------------------------------------

/// Roadmap (Phase 12): the first pull of an external image is fetched
/// from upstream and cached; a second node's pull is served entirely
/// by the cluster — zero upstream requests.
#[tokio::test]
async fn pull_through_caches_once_then_serves_peers() {
    use reliaburger::grill::image::ImageReference;
    use std::sync::atomic::Ordering;

    // The "upstream" (Docker Hub stand-in): an in-process registry
    // with a request counter. Single-segment repo name — our registry
    // routes one path segment; real upstreams with nested names work
    // through OciUpstream just the same.
    let (upstream, upstream_hits) = Registry::start_counted(9).await;
    push_test_image(&upstream.base_url(), "nginx", "v1").await;

    let image = ImageReference::parse(&format!("{}/nginx:v1", upstream.addr)).unwrap();
    let cached_repo = format!("cache/{}/nginx", upstream.addr);

    // Node A: first pull fills the cache from upstream.
    let node_a = Registry::start(1, false).await;
    let source_a = cluster_source_with_upstream(&node_a);
    let paths = source_a
        .ensure_external_image_with_peers(&image, &[])
        .await
        .unwrap()
        .expect("pull-through should serve the image");
    assert_eq!(paths.layers.len(), 1);
    // The runtime re-hashes the config blob against this digest before it
    // trusts the image's entrypoint and user, so it must be the full value.
    assert_eq!(
        reliaburger::pickle::store::compute_sha256(&std::fs::read(&paths.config).unwrap()).as_str(),
        paths.config_digest
    );
    let first_pull_hits = upstream_hits.load(Ordering::SeqCst);
    assert!(first_pull_hits > 0, "first pull must reach upstream");
    {
        let catalog = node_a.state.catalog.read().await;
        let cached = catalog.get_manifest_by_tag(&cached_repo, "v1");
        assert!(
            cached.is_some_and(|manifest| !manifest.is_index()),
            "a single-platform image is cached as itself under {cached_repo}"
        );
    }

    // Node B: same image, catalog replicated (copied here), peers = A.
    // Zero further upstream requests.
    let node_b = Registry::start(2, false).await;
    *node_b.state.catalog.write().await = node_a.state.catalog.read().await.clone();
    let source_b = cluster_source_with_upstream(&node_b);
    let peers = vec![Peer {
        node_id: 1,
        base_url: node_a.base_url(),
    }];
    source_b
        .ensure_external_image_with_peers(&image, &peers)
        .await
        .unwrap()
        .expect("cached image should be served");

    assert_eq!(
        upstream_hits.load(Ordering::SeqCst),
        first_pull_hits,
        "second node's pull must not touch upstream"
    );
}

/// F03 U1: once applies bind every image, pulls ask for `nginx:v1@sha256:…`
/// and never for the bare tag. The cache must still remember the tag, or
/// an apply with upstream down could never bind from it (decision 2).
#[tokio::test]
async fn a_bound_pull_through_remembers_the_tag_for_binding_offline() {
    use reliaburger::grill::image::ImageReference;
    use reliaburger::pickle::binding::{BindSource, Binding, bind_image};
    use reliaburger::pickle::upstream::{OciUpstream, UpstreamRegistry};

    let (upstream, _) = Registry::start_counted(9).await;
    push_test_image(&upstream.base_url(), "nginx", "v1").await;
    let tagged = format!("{}/nginx:v1", upstream.addr);
    let digest = OciUpstream::insecure_http(Default::default())
        .head_manifest_digest(&ImageReference::parse(&tagged).unwrap())
        .await
        .unwrap();
    let bound = ImageReference::parse(&format!("{tagged}@{}", digest.as_str())).unwrap();

    let node = Registry::start(1, false).await;
    cluster_source_with_upstream(&node)
        .ensure_external_image_with_peers(&bound, &[])
        .await
        .unwrap()
        .expect("pull-through should serve the bound image");

    // Upstream is now unreachable: the binder has no registry to ask.
    let catalog = node.state.catalog.read().await.clone();
    let binding = bind_image(&tagged, &catalog, None).await.unwrap();
    assert!(
        matches!(
            &binding,
            Binding::Bound { digest: cached, source: BindSource::Cache, .. } if *cached == digest
        ),
        "{binding:?}"
    );
}

/// An upstream that never answers for one repository and passes everything
/// else to a real client: a registry whose CDN edge has hung on one image.
struct StallingUpstream {
    inner: reliaburger::pickle::upstream::OciUpstream,
    stalled_repository: String,
}

impl reliaburger::pickle::upstream::UpstreamRegistry for StallingUpstream {
    fn head_manifest_digest<'a>(
        &'a self,
        image: &'a reliaburger::grill::image::ImageReference,
    ) -> reliaburger::pickle::upstream::UpstreamFuture<'a, Digest> {
        self.inner.head_manifest_digest(image)
    }

    fn fetch_manifest<'a>(
        &'a self,
        image: &'a reliaburger::grill::image::ImageReference,
    ) -> reliaburger::pickle::upstream::UpstreamFuture<
        'a,
        reliaburger::pickle::upstream::UpstreamManifest,
    > {
        self.inner.fetch_manifest(image)
    }

    fn fetch_root<'a>(
        &'a self,
        image: &'a reliaburger::grill::image::ImageReference,
    ) -> reliaburger::pickle::upstream::UpstreamFuture<
        'a,
        reliaburger::pickle::upstream::UpstreamRoot,
    > {
        if image.repository == self.stalled_repository {
            return Box::pin(std::future::pending());
        }
        self.inner.fetch_root(image)
    }

    fn fetch_blob<'a>(
        &'a self,
        image: &'a reliaburger::grill::image::ImageReference,
        layer: &'a reliaburger::pickle::types::LayerDescriptor,
    ) -> reliaburger::pickle::upstream::UpstreamFuture<'a, Vec<u8>> {
        self.inner.fetch_blob(image, layer)
    }
}

/// #2424: a fill stuck on one image doesn't hold the cache fill of another.
/// One node-wide lock used to make every new image wait for the slow one.
#[tokio::test]
async fn a_stalled_pull_through_fill_does_not_hold_up_another_image() {
    use reliaburger::grill::image::ImageReference;

    let (upstream, _) = Registry::start_counted(9).await;
    push_test_image(&upstream.base_url(), "nginx", "v1").await;
    push_test_image(&upstream.base_url(), "redis", "v1").await;
    let stalled = ImageReference::parse(&format!("{}/nginx:v1", upstream.addr)).unwrap();
    let other = ImageReference::parse(&format!("{}/redis:v1", upstream.addr)).unwrap();

    let node = Registry::start(1, false).await;
    let mut source = cluster_source_for(&node);
    source.upstream = Some(Arc::new(StallingUpstream {
        inner: reliaburger::pickle::upstream::OciUpstream::insecure_http(Default::default()),
        stalled_repository: stalled.repository.clone(),
    }));
    let source = Arc::new(source);

    let stuck = {
        let source = Arc::clone(&source);
        tokio::spawn(async move { source.ensure_external_image_with_peers(&stalled, &[]).await })
    };
    // Let the stuck fill take its lock before the other one starts.
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!stuck.is_finished());

    let served = tokio::time::timeout(
        Duration::from_secs(10),
        source.ensure_external_image_with_peers(&other, &[]),
    )
    .await
    .expect("the second image waited for the stalled fill")
    .unwrap();
    assert!(served.is_some());
    stuck.abort();
}

/// D2: `pull_through = false` is a clean fall-through, not an error.
#[tokio::test]
async fn pull_through_disabled_is_a_fall_through() {
    use reliaburger::grill::image::ImageReference;

    let node = Registry::start(1, false).await;
    let mut source = cluster_source_with_upstream(&node);
    source.pull_through = false;

    let image = ImageReference::parse("redis:7").unwrap();
    let result = source
        .ensure_external_image_with_peers(&image, &[])
        .await
        .unwrap();
    assert!(result.is_none());
}

/// D2: a stale cache whose upstream is unreachable serves the stale
/// copy — availability over freshness.
#[tokio::test]
async fn pull_through_serves_stale_when_upstream_down() {
    use reliaburger::grill::image::ImageReference;

    // The upstream host is a dead port.
    let dead_port = {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        listener.local_addr().unwrap().port()
    };
    let image = ImageReference::parse(&format!("127.0.0.1:{dead_port}/library/redis:v1")).unwrap();
    let cached_repo = format!("cache/127.0.0.1:{dead_port}/library/redis");

    // Node A holds the (ancient — UNIX_EPOCH, i.e. stale) cached copy.
    let node_a = Registry::start(1, false).await;
    let config_bytes = br#"{"architecture":"arm64"}"#.to_vec();
    let config_digest = compute_sha256(&config_bytes);
    let layer_bytes = vec![9u8; 2048];
    let layer_digest = compute_sha256(&layer_bytes);
    node_a
        .state
        .store
        .write_blob(&config_bytes, &config_digest)
        .unwrap();
    node_a
        .state
        .store
        .write_blob(&layer_bytes, &layer_digest)
        .unwrap();
    let (_, catalog) = manifest_with_holders(
        &cached_repo,
        &config_digest,
        std::slice::from_ref(&layer_digest),
        &[2048],
        &[1],
    );
    write_manifest_blob(&node_a, &cached_repo);

    // Node B pulls it: stale → HEAD fails → serve stale via P2P.
    let node_b = Registry::start(2, false).await;
    *node_b.state.catalog.write().await = catalog;
    let source_b = cluster_source_with_upstream(&node_b);
    let peers = vec![Peer {
        node_id: 1,
        base_url: node_a.base_url(),
    }];

    source_b
        .ensure_external_image_with_peers(&image, &peers)
        .await
        .unwrap()
        .expect("stale cache should still serve when upstream is down");
    assert!(node_b.state.store.has_blob(&layer_digest));
}

/// The heal loop caps its work per tick: with three under-replicated
/// images and a cap of one, exactly one is healed per pass.
#[tokio::test]
async fn heal_tick_respects_per_tick_cap() {
    use reliaburger::pickle::replication::heal_tick;

    let leader = Registry::start(1, false).await;
    push_test_image(&leader.base_url(), "app-a", "v1").await;
    push_test_image(&leader.base_url(), "app-b", "v1").await;
    push_test_image(&leader.base_url(), "app-c", "v1").await;
    let catalog = leader.state.catalog.read().await.clone();

    let joiner = Registry::start(2, false).await;
    // Independent standalone fixtures receive the committed metadata explicitly.
    *joiner.state.catalog.write().await = catalog.clone();
    let peers = vec![
        Peer {
            node_id: 1,
            base_url: leader.base_url(),
        },
        Peer {
            node_id: 2,
            base_url: joiner.base_url(),
        },
    ];

    let outcome = heal_tick(
        &catalog,
        &leader.state,
        &peers,
        &BTreeSet::from([1, 2]),
        2,
        1,
        &reqwest::Client::new(),
    )
    .await;

    assert!(outcome.errors.is_empty());
    assert_eq!(
        outcome.confirmed_images.len(),
        1,
        "cap of 1 means one manifest per tick"
    );
}

// ---------------------------------------------------------------------------
// Multi-platform images
// ---------------------------------------------------------------------------

/// Push a two-platform image (`linux/amd64`, `linux/arm64`) the way the build
/// runner does: blobs, each platform manifest by digest, then the index under
/// `tag`. Returns each platform's config digest, amd64 first.
async fn push_multi_platform_image(registry: &Registry, repo: &str, tag: &str) -> Vec<Digest> {
    let client = reqwest::Client::new();
    let base_url = registry.base_url();

    let mut entries = Vec::new();
    let mut configs = Vec::new();
    for architecture in ["amd64", "arm64"] {
        let config = format!(r#"{{"architecture":"{architecture}","os":"linux"}}"#).into_bytes();
        let layer = format!("{repo} layer for {architecture}").into_bytes();
        let config_digest = compute_sha256(&config);
        let layer_digest = compute_sha256(&layer);
        let manifest = serde_json::to_vec(&serde_json::json!({
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.manifest.v1+json",
            "config": {
                "mediaType": "application/vnd.oci.image.config.v1+json",
                "digest": config_digest.as_str(),
                "size": config.len(),
            },
            "layers": [{
                "mediaType": "application/vnd.oci.image.layer.v1.tar+gzip",
                "digest": layer_digest.as_str(),
                "size": layer.len(),
            }],
        }))
        .unwrap();
        for (digest, bytes) in [(&config_digest, config), (&layer_digest, layer)] {
            let response = client
                .post(format!(
                    "{base_url}/v2/{repo}/blobs/uploads/?digest={}",
                    digest.as_str()
                ))
                .body(bytes)
                .send()
                .await
                .unwrap();
            assert_eq!(response.status().as_u16(), 201, "blob upload failed");
        }
        let manifest_digest = compute_sha256(&manifest);
        entries.push(serde_json::json!({
            "mediaType": "application/vnd.oci.image.manifest.v1+json",
            "digest": manifest_digest.as_str(),
            "size": manifest.len(),
            "platform": { "os": "linux", "architecture": architecture },
        }));
        let response = client
            .put(format!(
                "{base_url}/v2/{repo}/manifests/{}",
                manifest_digest.as_str()
            ))
            .body(manifest)
            .send()
            .await
            .unwrap();
        assert_eq!(
            response.status().as_u16(),
            201,
            "platform manifest put failed"
        );
        configs.push(config_digest);
    }
    let index = serde_json::to_vec(&serde_json::json!({
        "schemaVersion": 2,
        "mediaType": "application/vnd.oci.image.index.v1+json",
        "manifests": entries,
    }))
    .unwrap();
    let response = client
        .put(format!("{base_url}/v2/{repo}/manifests/{tag}"))
        .body(index)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 201, "index put failed");
    configs
}

/// A multi-platform image resolves to the node's own platform: the tag names
/// the index, and each architecture gets its own config and layer, fetched
/// from a peer that holds them.
#[tokio::test]
async fn a_multi_platform_image_pulls_the_nodes_own_platform() {
    let holder = Registry::start(1, false).await;
    let configs = push_multi_platform_image(&holder, "burger", "v1").await;
    let catalog = holder.state.catalog.read().await.clone();
    assert!(
        catalog
            .get_manifest_by_tag("burger", "v1")
            .unwrap()
            .is_index()
    );

    let peers = vec![Peer {
        node_id: 1,
        base_url: holder.base_url(),
    }];
    for (architecture, config) in [("amd64", &configs[0]), ("aarch64", &configs[1])] {
        let puller = Registry::start(3, false).await;
        *puller.state.catalog.write().await = catalog.clone();
        let source = cluster_source_for(&puller);
        let blobs = source
            .ensure_image_local_for_architecture("burger", "v1", &peers, architecture)
            .await
            .unwrap()
            .expect("the catalogue knows the image");
        assert_eq!(
            blobs.config_digest,
            config.as_str(),
            "{architecture} must get its own platform's config"
        );
        assert_eq!(
            blobs.layers.len(),
            1,
            "one layer, not the platform manifests"
        );
        for path in blobs.layers.iter().chain([&blobs.config]) {
            assert!(path.exists(), "{} was not fetched", path.display());
        }
    }
}

/// A node whose architecture the index doesn't offer gets an error naming it,
/// not the wrong image.
#[tokio::test]
async fn a_multi_platform_image_without_the_nodes_platform_is_refused() {
    let holder = Registry::start(1, false).await;
    push_multi_platform_image(&holder, "burger", "v1").await;
    let source = cluster_source_for(&holder);
    let err = source
        .ensure_image_local_for_architecture("burger", "v1", &[], "riscv64")
        .await
        .unwrap_err();
    assert!(
        matches!(
            err,
            reliaburger::pickle::types::PickleError::NoPlatformManifest { .. }
        ),
        "{err}"
    );
}

/// A multi-platform upstream image goes through the pull-through cache whole:
/// the cached tag names the upstream index, and a node of each architecture
/// gets its own platform's manifest and layers, whichever node pulls first.
/// The cache used to store only the first puller's platform, so a node of the
/// other architecture got the wrong image (#353).
#[tokio::test]
async fn pull_through_caches_every_platform_of_a_multi_platform_image() {
    use reliaburger::grill::image::ImageReference;
    use std::sync::atomic::Ordering;

    let (upstream, upstream_hits) = Registry::start_counted(9).await;
    let configs = push_multi_platform_image(&upstream, "burger", "v1").await;
    let upstream_index = upstream
        .state
        .catalog
        .read()
        .await
        .get_manifest_by_tag("burger", "v1")
        .unwrap()
        .digest
        .clone();

    let image = ImageReference::parse(&format!("{}/burger:v1", upstream.addr)).unwrap();
    let cached_repo = format!("cache/{}/burger", upstream.addr);

    // An amd64 node fills the cache first.
    let node_a = Registry::start(1, false).await;
    let blobs = cluster_source_with_upstream(&node_a)
        .ensure_external_image_for_architecture(&image, &[], "amd64")
        .await
        .unwrap()
        .expect("pull-through should serve the image");
    assert_eq!(
        blobs.config_digest,
        configs[0].as_str(),
        "amd64 must get the amd64 image"
    );
    {
        let catalog = node_a.state.catalog.read().await;
        let cached = catalog.get_manifest_by_tag(&cached_repo, "v1").unwrap();
        assert!(cached.is_index(), "the cached tag must name the index");
        assert_eq!(cached.digest, upstream_index);
    }

    // An arm64 node sharing the catalogue asks for the same tag: it gets the
    // arm64 image, filled from upstream on demand.
    let node_b = Registry::start(2, false).await;
    *node_b.state.catalog.write().await = node_a.state.catalog.read().await.clone();
    let peers_b = vec![Peer {
        node_id: 1,
        base_url: node_a.base_url(),
    }];
    let blobs = cluster_source_with_upstream(&node_b)
        .ensure_external_image_for_architecture(&image, &peers_b, "arm64")
        .await
        .unwrap()
        .expect("pull-through should serve the image");
    assert_eq!(
        blobs.config_digest,
        configs[1].as_str(),
        "arm64 must get the arm64 image, not the first puller's"
    );
    assert_eq!(blobs.layers.len(), 1);
    for path in blobs.layers.iter().chain([&blobs.config]) {
        assert!(path.exists(), "{} was not stored", path.display());
    }

    // Both platforms are cached now: a third node pulls either one from its
    // peers without another upstream request.
    let hits = upstream_hits.load(Ordering::SeqCst);
    let node_c = Registry::start(3, false).await;
    *node_c.state.catalog.write().await = node_b.state.catalog.read().await.clone();
    let peers_c = vec![
        Peer {
            node_id: 1,
            base_url: node_a.base_url(),
        },
        Peer {
            node_id: 2,
            base_url: node_b.base_url(),
        },
    ];
    let source_c = cluster_source_with_upstream(&node_c);
    for (architecture, config) in [("amd64", &configs[0]), ("arm64", &configs[1])] {
        let blobs = source_c
            .ensure_external_image_for_architecture(&image, &peers_c, architecture)
            .await
            .unwrap()
            .expect("cached image should be served");
        assert_eq!(blobs.config_digest, config.as_str(), "{architecture}");
    }
    assert_eq!(
        upstream_hits.load(Ordering::SeqCst),
        hits,
        "cached platforms must not touch upstream"
    );
}

// ---------------------------------------------------------------------------
// Cosign signatures (F03 U3, #361)
// ---------------------------------------------------------------------------

/// The image `cosign sign --key` signed for `tests/fixtures/cosign/`.
const COSIGN_SIGNED_DIGEST: &str =
    "sha256:5a90fa845f2397b0d429dd19ae5f64aaf0007eaea308c935e7cab63a8c820cce";

fn cosign_fixture(name: &str) -> Vec<u8> {
    std::fs::read(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/cosign")
            .join(name),
    )
    .unwrap()
}

fn cosign_key(name: &str) -> reliaburger::pickle::cosign::CosignKey {
    reliaburger::pickle::cosign::CosignKey::from_pem(
        &String::from_utf8(cosign_fixture(name)).unwrap(),
    )
    .unwrap()
}

/// Push blobs and then a manifest byte for byte, so its digest is cosign's.
async fn push_raw(base_url: &str, repo: &str, tag: &str, blobs: &[Vec<u8>], manifest: Vec<u8>) {
    let client = reqwest::Client::new();
    for bytes in blobs {
        let response = client
            .post(format!(
                "{base_url}/v2/{repo}/blobs/uploads/?digest={}",
                compute_sha256(bytes).as_str()
            ))
            .body(bytes.clone())
            .send()
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), 201, "blob upload failed");
    }
    let media_type = serde_json::from_slice::<serde_json::Value>(&manifest).unwrap()["mediaType"]
        .as_str()
        .unwrap()
        .to_string();
    let response = client
        .put(format!("{base_url}/v2/{repo}/manifests/{tag}"))
        .header("Content-Type", media_type)
        .body(manifest)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 201, "manifest put failed");
}

/// An upstream registry holding the fixture image, its `.sig`, and an
/// unsigned image, all in the `fixture` repository.
async fn signed_upstream() -> (Registry, Arc<std::sync::atomic::AtomicUsize>) {
    let (upstream, hits) = Registry::start_counted(9).await;
    let base = upstream.base_url();
    push_raw(
        &base,
        "fixture",
        "v1",
        &[
            cosign_fixture("image-config.json"),
            cosign_fixture("image-layer.tar.gz"),
        ],
        cosign_fixture("image-manifest.json"),
    )
    .await;
    push_raw(
        &base,
        "fixture",
        &format!(
            "sha256-{}.sig",
            COSIGN_SIGNED_DIGEST.trim_start_matches("sha256:")
        ),
        &[
            cosign_fixture("signature-config.json"),
            cosign_fixture("payload.json"),
        ],
        cosign_fixture("signature-manifest.json"),
    )
    .await;
    push_test_image(&base, "fixture", "unsigned").await;
    (upstream, hits)
}

async fn digest_of(registry: &Registry, repo: &str, tag: &str) -> Digest {
    let catalog = registry.state.catalog.read().await;
    catalog
        .get_manifest_by_tag(repo, tag)
        .unwrap()
        .digest
        .clone()
}

/// Real cosign output, served by a real registry, read over the OCI
/// protocol: the signed image verifies, another key and an unsigned image
/// don't.
#[tokio::test]
async fn cosign_signature_verifies_straight_from_the_registry() {
    use reliaburger::grill::image::ImageReference;
    use reliaburger::pickle::cosign::{CosignError, fetch_signature, verify_signature};

    let (upstream, _) = signed_upstream().await;
    let signed = Digest::new(COSIGN_SIGNED_DIGEST).unwrap();
    assert_eq!(digest_of(&upstream, "fixture", "v1").await, signed);
    let image = ImageReference::parse(&format!("{}/fixture:v1", upstream.addr)).unwrap();
    let client = reliaburger::pickle::upstream::OciUpstream::insecure_http(Default::default());

    let payloads = fetch_signature(&client, &image, &signed).await.unwrap();
    verify_signature(&signed, &payloads, &[cosign_key("cosign.pub")]).unwrap();
    assert!(matches!(
        verify_signature(&signed, &payloads, &[cosign_key("other.pub")]),
        Err(CosignError::NotVerified { .. })
    ));

    let unsigned = digest_of(&upstream, "fixture", "unsigned").await;
    assert!(matches!(
        fetch_signature(&client, &image, &unsigned).await,
        Err(CosignError::SignatureUnavailable { .. })
    ));
}

/// With the pull-through cache on, the signature is cached beside the image
/// it signs: the first check asks upstream, the next one doesn't.
#[tokio::test]
async fn cosign_signature_is_read_through_the_pull_through_cache() {
    use reliaburger::grill::image::ImageReference;
    use reliaburger::pickle::cosign::{CosignError, signature_tag, verify_signature};
    use std::sync::atomic::Ordering;

    let (upstream, hits) = signed_upstream().await;
    let signed = Digest::new(COSIGN_SIGNED_DIGEST).unwrap();
    let image = ImageReference::parse(&format!("{}/fixture@{COSIGN_SIGNED_DIGEST}", upstream.addr))
        .unwrap();

    let node = Registry::start(1, false).await;
    let source = cluster_source_with_upstream(&node);
    // The signed image itself pulls through the cache, pinned by digest.
    source
        .ensure_external_image_with_peers(&image, &[])
        .await
        .unwrap()
        .expect("the signed image pulls through the cache");

    let payloads = source
        .cosign_signature(&image, &signed)
        .await
        .unwrap()
        .expect("the cache is on");
    verify_signature(&signed, &payloads, &[cosign_key("cosign.pub")]).unwrap();
    let cached_repo = format!("cache/{}/fixture", upstream.addr);
    assert!(
        node.state
            .catalog
            .read()
            .await
            .get_manifest_by_tag(&cached_repo, &signature_tag(&signed))
            .is_some(),
        "the .sig image is cached under {cached_repo}"
    );

    let after_first = hits.load(Ordering::SeqCst);
    let again = source
        .cosign_signature(&image, &signed)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(again, payloads);
    assert_eq!(
        hits.load(Ordering::SeqCst),
        after_first,
        "a fresh cached signature must not touch upstream"
    );

    let unsigned = digest_of(&upstream, "fixture", "unsigned").await;
    assert!(matches!(
        source.cosign_signature(&image, &unsigned).await,
        Err(CosignError::SignatureUnavailable { .. })
    ));

    let mut off = cluster_source_with_upstream(&node);
    off.pull_through = false;
    assert!(
        off.cosign_signature(&image, &signed)
            .await
            .unwrap()
            .is_none()
    );
}

// ---------------------------------------------------------------------------
// Tag deletion and untagged-image expiry (#697)
// ---------------------------------------------------------------------------

/// D15-A: deleting the only tag leaves the image pullable by digest; once
/// it has been untagged for `gc_retain_days` (zero here) expiry removes it,
/// and the ordinary two-phase GC reclaims every one of its blobs.
#[tokio::test]
async fn deleting_a_tag_untags_and_expiry_reclaims_layers() {
    use reliaburger::pickle::gc::{GcConfig, gc_candidates};

    let registry = Registry::start(1, true).await;
    let base = registry.base_url();
    push_test_image(&base, "short-lived", "v1").await;
    let manifest = registry
        .state
        .catalog
        .read()
        .await
        .get_manifest_by_tag("short-lived", "v1")
        .unwrap()
        .clone();
    let client = reqwest::Client::new();

    let deleted = client
        .delete(format!("{base}/v2/short-lived/manifests/v1"))
        .send()
        .await
        .unwrap();
    assert_eq!(deleted.status(), reqwest::StatusCode::ACCEPTED);
    let by_tag = client
        .get(format!("{base}/v2/short-lived/manifests/v1"))
        .send()
        .await
        .unwrap();
    assert_eq!(by_tag.status(), reqwest::StatusCode::NOT_FOUND);
    let by_digest = client
        .get(format!(
            "{base}/v2/short-lived/manifests/{}",
            manifest.digest.as_str()
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(
        by_digest.status(),
        reqwest::StatusCode::OK,
        "an untagged image stays pullable by digest until it expires"
    );
    // The untagging survives a restart.
    let persisted =
        ManifestCatalog::load_from(registry.state.persist_path.as_ref().unwrap()).unwrap();
    assert!(
        persisted
            .untagged_since("short-lived", &manifest.digest)
            .is_some()
    );

    let expired = registry
        .state
        .expire_untagged_manifests(u64::MAX, Duration::ZERO, &Default::default())
        .await
        .unwrap();
    assert_eq!(expired.len(), 1);
    assert_eq!(expired[0].digest, manifest.digest);

    let config = GcConfig {
        retain_days: 0,
        node_id: 1,
        orphan_grace: Duration::ZERO,
        pinned_digests: Default::default(),
    };
    let catalog = registry.state.catalog.read().await.clone();
    let nominated = gc_candidates(
        &registry.state.store,
        &catalog,
        &Default::default(),
        &config,
    )
    .unwrap();
    let report = nominated.report(1).expect("expired blobs are nominated");
    let removed = registry.state.collect_garbage(report).await.unwrap();
    for digest in manifest.referenced_digests() {
        assert!(removed.contains(digest), "{digest} was not reclaimed");
        assert!(!registry.state.store.has_blob(digest));
    }
}

/// OCI lets a registry refuse manifest deletion by digest; Pickle does, so
/// an image only ever leaves through untagging and expiry.
#[tokio::test]
async fn delete_by_digest_is_unsupported() {
    let registry = Registry::start(1, false).await;
    let base = registry.base_url();
    push_test_image(&base, "pinned", "v1").await;
    let digest = registry
        .state
        .catalog
        .read()
        .await
        .get_manifest_by_tag("pinned", "v1")
        .unwrap()
        .digest
        .clone();

    let response = reqwest::Client::new()
        .delete(format!("{base}/v2/pinned/manifests/{}", digest.as_str()))
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), reqwest::StatusCode::METHOD_NOT_ALLOWED);
    let body: serde_json::Value = response.json().await.unwrap();
    assert_eq!(body["errors"][0]["code"], "UNSUPPORTED");
    assert!(
        registry
            .state
            .catalog
            .read()
            .await
            .get_manifest_by_tag("pinned", "v1")
            .is_some()
    );
}

/// Tag deletion is a write: it takes the same repository write scope as a
/// push. A reader, or a deployer scoped to another namespace, is refused.
#[tokio::test]
async fn tag_delete_needs_repository_write_scope() {
    use reliaburger::sesame::types::{ApiRole, TokenScope};

    let registry = Registry::start(1, false).await;
    push_test_image(&registry.base_url(), "team-a/web", "v1").await;
    push_test_image(&registry.base_url(), "team-b/web", "v1").await;

    let tokens = reliaburger::sesame::auth::new_token_store();
    let team_a = TokenScope {
        apps: None,
        namespaces: Some(vec!["team-a".into()]),
    };
    let mut plaintext = Vec::new();
    for (name, role, scope) in [
        ("team-a-ci", ApiRole::Deployer, team_a.clone()),
        ("reader", ApiRole::ReadOnly, TokenScope::default()),
    ] {
        let created = reliaburger::sesame::token::create_token(name, role, scope, None).unwrap();
        tokens.write().await.push(created.token);
        plaintext.push(created.plaintext);
    }
    let mut authed = registry.state.clone();
    authed.auth = Some(reliaburger::sesame::auth::AuthState::new(
        tokens,
        Some("service-token".into()),
    ));
    authed.allow_unauthenticated_bootstrap = false;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        axum::serve(listener, router(authed)).await.ok();
    });
    let client = reqwest::Client::new();
    let delete = |repository: &str, token: Option<&str>| {
        let request = client.delete(format!("{base}/v2/{repository}/manifests/v1"));
        match token {
            Some(token) => request.bearer_auth(token),
            None => request,
        }
    };

    let anonymous = delete("team-a/web", None).send().await.unwrap();
    assert_eq!(anonymous.status(), reqwest::StatusCode::UNAUTHORIZED);
    let reader = delete("team-a/web", Some(&plaintext[1]))
        .send()
        .await
        .unwrap();
    assert_eq!(reader.status(), reqwest::StatusCode::FORBIDDEN);
    let other_namespace = delete("team-b/web", Some(&plaintext[0]))
        .send()
        .await
        .unwrap();
    assert_eq!(other_namespace.status(), reqwest::StatusCode::FORBIDDEN);
    let own_namespace = delete("team-a/web", Some(&plaintext[0]))
        .send()
        .await
        .unwrap();
    assert_eq!(own_namespace.status(), reqwest::StatusCode::ACCEPTED);

    let catalog = registry.state.catalog.read().await;
    assert!(catalog.get_manifest_by_tag("team-a/web", "v1").is_none());
    assert!(catalog.get_manifest_by_tag("team-b/web", "v1").is_some());
    drop(catalog);
    server.abort();
    let _ = server.await;
}
