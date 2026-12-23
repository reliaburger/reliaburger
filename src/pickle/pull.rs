//! Peer pull and pull-through cache for Pickle.
//!
//! When a node needs an image it doesn't have locally, it can:
//! 1. Pull layers from peers that already hold them (recorded in Raft)
//! 2. Fall back to Docker Hub via `oci-client` and cache the
//!    result in Pickle for other nodes to pull from peers next time.

use std::collections::BTreeSet;
use std::time::Duration;

use futures_util::StreamExt as _;
use sha2::{Digest as Sha2Digest, Sha256};

use super::replication::Peer;
use super::store::BlobStore;
use super::types::{Digest, ManifestCatalog, PickleError};

/// Hard ceiling on a single blob pulled from a peer (REG6).
///
/// A compromised peer could otherwise stream an unbounded body and exhaust
/// this node's memory. Real image layers are far smaller; a layer bigger
/// than this is refused rather than buffered. [`PeerTransferLimits`] keeps
/// a slow trickle from holding the connection open for ever either.
const MAX_PEER_BLOB_BYTES: usize = 2 * 1024 * 1024 * 1024;

/// How patient a peer blob pull is (#2773).
///
/// A pull has no whole-blob deadline: a big layer on a slow link or an
/// eMMC-backed peer takes as long as it takes. It fails only when the peer
/// goes quiet for `idle`, or when its average rate since the request falls
/// below `min_bytes_per_second` once `floor_grace` has passed.
#[derive(Debug, Clone, Copy)]
pub struct PeerTransferLimits {
    /// Longest wait for the response headers or for the next chunk.
    pub idle: Duration,
    /// Slowest average rate a transfer may keep up; `0` turns the floor off.
    pub min_bytes_per_second: u64,
    /// Head start before the floor applies, for connection set-up and the
    /// peer's first disk reads.
    pub floor_grace: Duration,
}

impl Default for PeerTransferLimits {
    /// Thirty seconds of silence fails a pull, as the old whole-blob
    /// deadline did, but a transfer that keeps moving at 64 KiB/s or
    /// better runs to the end. That is the floor upstream layer pulls use
    /// too. It sits far below anything a working peer manages (a Wyse
    /// node's eMMC sustains about 10 MB/s, a 10 Mbit/s link about
    /// 1.2 MB/s), yet it bounds the worst case: the largest blob allowed,
    /// 2 GiB, must arrive within about nine hours instead of never.
    fn default() -> Self {
        Self {
            idle: Duration::from_secs(30),
            min_bytes_per_second: 64 * 1024,
            floor_grace: Duration::from_secs(30),
        }
    }
}

/// Why a peer transfer gave up waiting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TransferStall {
    Idle,
    BelowFloor,
}

/// Tracks one peer transfer against its [`PeerTransferLimits`].
struct TransferWatch {
    limits: PeerTransferLimits,
    started: tokio::time::Instant,
    received: u64,
}

impl TransferWatch {
    fn start(limits: PeerTransferLimits) -> Self {
        Self {
            limits,
            started: tokio::time::Instant::now(),
            received: 0,
        }
    }

    /// The instant the next wait must end by, and which limit sets it:
    /// `idle` from now, or the moment the bytes received so far fall below
    /// the floor, whichever comes first.
    fn deadline(&self) -> (tokio::time::Instant, TransferStall) {
        let now = tokio::time::Instant::now();
        let idle = now.checked_add(self.limits.idle).unwrap_or(now);
        let Some(floor) = self.floor_deadline() else {
            return (idle, TransferStall::Idle);
        };
        if floor < idle {
            (floor, TransferStall::BelowFloor)
        } else {
            (idle, TransferStall::Idle)
        }
    }

    /// When the average rate drops under the floor unless more bytes
    /// arrive: `started + floor_grace + received / min_bytes_per_second`.
    /// `None` when the floor is off or the instant is beyond the clock.
    fn floor_deadline(&self) -> Option<tokio::time::Instant> {
        let floor = u128::from(self.limits.min_bytes_per_second);
        if floor == 0 {
            return None;
        }
        let earned_nanos = u128::from(self.received) * 1_000_000_000 / floor;
        let earned = Duration::from_nanos(u64::try_from(earned_nanos).ok()?);
        self.started
            .checked_add(self.limits.floor_grace)?
            .checked_add(earned)
    }

    fn stall_error(&self, stall: TransferStall) -> PickleError {
        let elapsed = self.started.elapsed();
        match stall {
            TransferStall::Idle => PickleError::ReplicationFailed(format!(
                "peer blob timed out: no bytes for {:?} after {} bytes",
                self.limits.idle, self.received
            )),
            TransferStall::BelowFloor => PickleError::ReplicationFailed(format!(
                "peer blob fell below the throughput floor: {} bytes in {elapsed:.1?}, \
                 under {} bytes/s",
                self.received, self.limits.min_bytes_per_second
            )),
        }
    }

    /// Wait for `future` under the current deadline.
    async fn wait<F: std::future::Future>(&self, future: F) -> Result<F::Output, PickleError> {
        let (deadline, stall) = self.deadline();
        tokio::time::timeout_at(deadline, future)
            .await
            .map_err(|_| self.stall_error(stall))
    }

    /// Count bytes that arrived.
    fn record(&mut self, bytes: usize) {
        self.received = self.received.saturating_add(bytes as u64);
    }
}

impl super::api::PickleState {
    /// Pull a blob while retaining repository and temporary-file ownership through
    /// caller cancellation. Failed deletion remains in the upload-session reaper.
    pub async fn pull_peer_blob(
        &self,
        peer: &Peer,
        repository: &str,
        digest: &Digest,
        client: &reqwest::Client,
        limits: PeerTransferLimits,
    ) -> Result<(), PickleError> {
        self.pull_peer_blob_with_access(peer, repository, digest, client, limits, None)
            .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn pull_peer_blob_with_access(
        &self,
        peer: &Peer,
        repository: &str,
        digest: &Digest,
        client: &reqwest::Client,
        limits: PeerTransferLimits,
        admitted: Option<super::lease::RegistryWriteAccess>,
    ) -> Result<(), PickleError> {
        let state = self.clone();
        let peer = peer.clone();
        let repository = repository.to_owned();
        let digest = digest.clone();
        let client = client.clone();
        tokio::spawn(async move {
            // Reuse a manifest's existing reader: taking another fair RwLock
            // reader while cleanup waits for the first would deadlock.
            let access = match admitted {
                Some(access) => access,
                None => {
                    state
                        .admit_repository_write(&repository, None, None, true)
                        .await?
                }
            };
            let store = state.store.clone();
            let verify = digest.clone();
            let cached = tokio::task::spawn_blocking(move || store.revalidate_blob(&verify))
                .await
                .map_err(|error| {
                    PickleError::ReplicationFailed(format!(
                        "peer cache verification failed: {error}"
                    ))
                })??;
            if cached {
                return Ok(());
            }
            let mut watch = TransferWatch::start(limits);
            let url = format!(
                "{}/v2/{repository}/blobs/{}",
                peer.base_url,
                digest.as_str()
            );
            let response = watch.wait(client.get(url).send()).await?.map_err(|error| {
                PickleError::ReplicationFailed(format!("peer blob request failed: {error}"))
            })?;
            if !response.status().is_success() {
                return Err(PickleError::BlobNotFound(digest));
            }
            if response
                .content_length()
                .is_some_and(|size| size > MAX_PEER_BLOB_BYTES as u64)
            {
                return Err(PickleError::ReplicationFailed(
                    "peer blob exceeds the size limit".into(),
                ));
            }
            let principal = Some(crate::sesame::auth::SYSTEM_PRINCIPAL);
            let id = state
                .initiate_owned_upload(&repository, principal, &access)
                .await?;
            let result = async {
                let writer = state
                    .sessions
                    .claim_writer(&id, &repository, principal)
                    .await
                    .ok_or_else(|| {
                        PickleError::ReplicationFailed(
                            "peer upload no longer admits a writer".into(),
                        )
                    })?;
                let mut stream = response.bytes_stream();
                let mut size = 0u64;
                while let Some(chunk) = watch.wait(stream.next()).await? {
                    let chunk = chunk.map_err(|error| {
                        PickleError::ReplicationFailed(format!("peer blob body failed: {error}"))
                    })?;
                    watch.record(chunk.len());
                    size = size
                        .checked_add(chunk.len() as u64)
                        .filter(|size| *size <= MAX_PEER_BLOB_BYTES as u64)
                        .ok_or_else(|| {
                            PickleError::ReplicationFailed(
                                "peer blob exceeds the size limit".into(),
                            )
                        })?;
                    state.store.write_upload_chunk(&id, &chunk).await?;
                    if !state
                        .sessions
                        .touch(&id, size, std::time::SystemTime::now())
                        .await
                    {
                        return Err(PickleError::ReplicationFailed(
                            "peer upload expired during transfer".into(),
                        ));
                    }
                }
                state
                    .store
                    .complete_upload_guarded(&id, &digest, Some(writer), access.guard.clone())
                    .await
            }
            .await;
            match result {
                Ok(()) => {
                    state.sessions.complete(&id).await;
                    Ok(())
                }
                Err(error) => {
                    state.sessions.retire(&id).await;
                    match state.store.cancel_upload(&id).await {
                        Ok(()) => {
                            state.sessions.complete(&id).await;
                            Err(error)
                        }
                        Err(cleanup) => Err(PickleError::ReplicationFailed(format!(
                            "{error}; peer upload cleanup remains pending: {cleanup}"
                        ))),
                    }
                }
            }
        })
        .await
        .map_err(|error| {
            PickleError::ReplicationFailed(format!("peer transfer task failed: {error}"))
        })?
    }
}

/// Low-level standalone copy from a peer node's OCI API.
/// Node lifecycle callers use [`super::api::PickleState::pull_peer_blob`] so
/// cancellation and failed cleanup retain repository/session ownership.
///
/// Downloads the blob via `GET /v2/{repository}/blobs/{digest}` and
/// verifies the SHA-256 digest before storing locally.
pub async fn pull_layer_from_peer(
    peer: &Peer,
    repository: &str,
    digest: &Digest,
    store: &BlobStore,
    client: &reqwest::Client,
    limits: PeerTransferLimits,
) -> Result<(), PickleError> {
    // Trust a cached blob only after re-verifying its digest (REG5). A
    // blob truncated by a crash mid-write, or corrupted on disk, must not
    // be served as valid — `revalidate_blob` removes it if it no longer
    // hashes to `digest`, so we refetch clean bytes below.
    if store.revalidate_blob(digest)? {
        return Ok(()); // Already cached locally and verified
    }

    // Preserve repository identity for upload ownership and quota boundaries,
    // even though the final blob bytes are content-addressed.
    let url = format!(
        "{}/v2/{}/blobs/{}",
        peer.base_url,
        repository,
        digest.as_str()
    );

    let mut watch = TransferWatch::start(limits);
    let resp = watch
        .wait(client.get(&url).send())
        .await?
        .map_err(|e| PickleError::ReplicationFailed(format!("peer {}: {e}", peer.node_id)))?;

    if !resp.status().is_success() {
        return Err(PickleError::BlobNotFound(digest.clone()));
    }

    // Bound the peer body (REG6): stream chunks under the transfer limits, refusing
    // anything past the hard cap so a hostile peer can't exhaust memory or
    // hold the connection open with a slow trickle. If the peer advertised
    // a Content-Length larger than the cap, reject before reading a byte.
    if let Some(len) = resp.content_length()
        && len > MAX_PEER_BLOB_BYTES as u64
    {
        return Err(PickleError::ReplicationFailed(format!(
            "peer {} blob is {len} bytes, over the {MAX_PEER_BLOB_BYTES} cap",
            peer.node_id
        )));
    }

    // Stream to a temp file, hashing incrementally, instead of buffering the
    // whole blob in RAM (M11). A 2 GiB layer used to sit fully in memory —
    // multiplied by every concurrent pull — before it was written. Now peak
    // memory is one chunk: chunks stream straight to the upload temp, the hash
    // is computed as they pass, and the verified temp is committed by rename
    // (no re-read). On any error the temp is dropped.
    let upload_id = store.initiate_upload().await.map_err(|e| {
        PickleError::ReplicationFailed(format!("peer {}: staging upload: {e}", peer.node_id))
    })?;

    let streamed = async {
        let mut stream = resp.bytes_stream();
        let mut hasher = Sha256::new();
        let mut total: usize = 0;
        while let Some(chunk) = watch.wait(stream.next()).await? {
            let chunk = chunk.map_err(|e| {
                PickleError::ReplicationFailed(format!(
                    "reading blob from peer {}: {e}",
                    peer.node_id
                ))
            })?;
            watch.record(chunk.len());
            total = total.saturating_add(chunk.len());
            if total > MAX_PEER_BLOB_BYTES {
                return Err(PickleError::ReplicationFailed(format!(
                    "peer {} blob exceeded the {MAX_PEER_BLOB_BYTES} byte cap",
                    peer.node_id
                )));
            }
            hasher.update(&chunk);
            store
                .write_upload_chunk(&upload_id, &chunk)
                .await
                .map_err(|e| {
                    PickleError::ReplicationFailed(format!(
                        "peer {}: writing blob to disk: {e}",
                        peer.node_id
                    ))
                })?;
        }
        let actual = Digest::from_sha256_hex(&hex::encode(hasher.finalize()));
        if actual.as_str() != digest.as_str() {
            return Err(PickleError::DigestMismatch {
                expected: digest.clone(),
                actual,
            });
        }
        Ok(())
    }
    .await;

    // On any failure, a stall included, drop the temp.
    match streamed {
        Ok(()) => {}
        Err(e) => {
            store.cancel_upload(&upload_id).await.map_err(|cleanup| {
                PickleError::ReplicationFailed(format!("{e}; upload cleanup failed: {cleanup}"))
            })?;
            return Err(e);
        }
    }

    // Digest verified above; commit the temp into the blob store by rename.
    store.commit_upload_as_blob(&upload_id, digest).await?;
    Ok(())
}

/// Pull all layers of a manifest from peers.
///
/// For each layer, finds a peer that holds it (from Raft layer_locations)
/// and downloads it. Skips layers already cached locally.
pub async fn pull_manifest_layers(
    digests: &[Digest],
    repository: &str,
    catalog: &ManifestCatalog,
    available_peers: &[Peer],
    store: &BlobStore,
    client: &reqwest::Client,
    limits: PeerTransferLimits,
) -> Result<(), PickleError> {
    for digest in digests {
        if store.has_blob(digest) {
            continue;
        }

        let holders = catalog.layer_holders(digest.as_str());
        let peer = find_peer_for_layer(&holders, available_peers);

        match peer {
            Some(p) => {
                pull_layer_from_peer(p, repository, digest, store, client, limits).await?;
            }
            None => {
                return Err(PickleError::ReplicationFailed(format!(
                    "no peer holds layer {}",
                    digest
                )));
            }
        }
    }
    Ok(())
}

/// Find a peer from the available list that holds a specific layer.
fn find_peer_for_layer<'a>(holders: &BTreeSet<u64>, peers: &'a [Peer]) -> Option<&'a Peer> {
    peers.iter().find(|p| holders.contains(&p.node_id))
}

/// Check whether the local catalogued image has every verified blob.
///
/// This read-only library query performs no external pull and promises no
/// runtime image availability. It is exercised by the Pickle cluster tests;
/// runtime preparation uses the image store's separate pull/verification path.
/// Returns `Ok(false)` for a missing manifest, missing blob or corrupt blob,
/// and an error when a blob can't be read.
pub fn image_available_locally(
    repository: &str,
    tag: &str,
    catalog: &ManifestCatalog,
    store: &BlobStore,
) -> Result<bool, PickleError> {
    let Some(manifest) = catalog.get_manifest_by_tag(repository, tag) else {
        return Ok(false);
    };

    // Everything the tag pins must be local *and valid* — the manifest
    // blob too (REG1), or this node cannot serve the manifest GET. On the
    // deploy/verify path we revalidate rather than trust existence (REG5):
    // a truncated or corrupt cached blob is not "available", and
    // `revalidate_blob` removes it so the next pull refetches clean bytes.
    for digest in manifest.referenced_digests() {
        if !store.revalidate_blob(digest)? {
            return Ok(false);
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pickle::replication::Peer;
    use crate::pickle::store::compute_sha256;
    use crate::pickle::types::{ImageManifest, LayerDescriptor, ManifestCatalog, ManifestCommit};
    use std::collections::BTreeSet;
    use std::time::SystemTime;

    fn floor_limits() -> PeerTransferLimits {
        PeerTransferLimits {
            idle: Duration::from_secs(30),
            min_bytes_per_second: 1_000,
            floor_grace: Duration::from_secs(1),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn floor_never_blames_the_peer_for_bytes_already_waiting() {
        // A node too busy to keep up leaves bytes queued. They arrived, so
        // the peer kept pace: the floor must not cut the transfer while a
        // chunk is ready, however far behind the floor's schedule the
        // node has fallen (#3110).
        let watch = TransferWatch::start(floor_limits());
        tokio::time::advance(Duration::from_secs(60)).await;
        assert!(watch.wait(std::future::ready(())).await.is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn floor_cuts_a_transfer_that_waits_on_a_peer_behind_its_schedule() {
        let mut watch = TransferWatch::start(floor_limits());
        watch.record(500);
        // 500 bytes earn half a second on top of the one-second grace.
        tokio::time::advance(Duration::from_millis(1_400)).await;
        let waited = tokio::time::Instant::now();
        let error = watch.wait(std::future::pending::<()>()).await.unwrap_err();
        assert!(error.to_string().contains("throughput floor"), "{error}");
        assert_eq!(waited.elapsed(), Duration::from_millis(100));
    }

    fn test_digest(suffix: &str) -> Digest {
        Digest(format!("sha256:{suffix:0>64}"))
    }

    /// A digest that actually matches `content`, so `revalidate_blob`
    /// accepts a blob written with these bytes (REG5).
    fn content_digest(content: &[u8]) -> Digest {
        compute_sha256(content)
    }

    /// Write a blob whose stored bytes hash to its own digest, so the
    /// REG5 revalidation on the deploy path accepts it.
    fn write_valid_blob(store: &BlobStore, digest: &Digest, content: &[u8]) {
        store.write_blob(content, digest).unwrap();
    }

    fn test_layer(suffix: &str) -> LayerDescriptor {
        LayerDescriptor {
            digest: test_digest(suffix),
            size: 1024,
            media_type: "application/vnd.oci.image.layer.v1.tar+gzip".to_string(),
            platform: None,
        }
    }

    fn test_manifest(repo: &str) -> ImageManifest {
        ImageManifest {
            digest: test_digest("manifest1"),
            config: test_layer("config1"),
            layers: vec![test_layer("layer1"), test_layer("layer2")],
            repository: repo.to_string(),
            tags: BTreeSet::new(),
            total_size: 3072,
            pushed_at: SystemTime::UNIX_EPOCH,
            pushed_by: 1,
            signature: None,
        }
    }

    #[test]
    fn find_peer_for_layer_returns_matching_peer() {
        let peers = vec![
            Peer {
                node_id: 1,
                base_url: "http://1".to_string(),
            },
            Peer {
                node_id: 2,
                base_url: "http://2".to_string(),
            },
        ];
        let holders = BTreeSet::from([2]);
        let peer = find_peer_for_layer(&holders, &peers).unwrap();
        assert_eq!(peer.node_id, 2);
    }

    #[test]
    fn find_peer_for_layer_returns_none_when_no_match() {
        let peers = vec![Peer {
            node_id: 1,
            base_url: "http://1".to_string(),
        }];
        let holders = BTreeSet::from([99]);
        assert!(find_peer_for_layer(&holders, &peers).is_none());
    }

    /// A manifest whose every referenced digest matches real content, so
    /// the REG5 revalidation on the deploy path can accept the blobs.
    fn valid_manifest(repo: &str) -> (ImageManifest, Vec<(Digest, Vec<u8>)>) {
        let config = content_digest(b"config-content");
        let layer1 = content_digest(b"layer1-content");
        let layer2 = content_digest(b"layer2-content");
        let manifest_bytes = b"manifest-content".to_vec();
        let manifest_digest = content_digest(&manifest_bytes);
        let mk = |digest: Digest| LayerDescriptor {
            digest,
            size: 1024,
            media_type: "application/vnd.oci.image.layer.v1.tar+gzip".to_string(),
            platform: None,
        };
        let manifest = ImageManifest {
            digest: manifest_digest.clone(),
            config: mk(config.clone()),
            layers: vec![mk(layer1.clone()), mk(layer2.clone())],
            repository: repo.to_string(),
            tags: BTreeSet::new(),
            total_size: 3072,
            pushed_at: SystemTime::UNIX_EPOCH,
            pushed_by: 1,
            signature: None,
        };
        let blobs = vec![
            (manifest_digest, manifest_bytes),
            (config, b"config-content".to_vec()),
            (layer1, b"layer1-content".to_vec()),
            (layer2, b"layer2-content".to_vec()),
        ];
        (manifest, blobs)
    }

    #[test]
    fn image_available_locally_true_when_all_blobs_present() {
        let dir = tempfile::tempdir().unwrap();
        let store = BlobStore::new(dir.path());

        let (manifest, blobs) = valid_manifest("myapp");
        // Write all blobs with content matching their digest (REG5).
        for (digest, content) in &blobs {
            write_valid_blob(&store, digest, content);
        }

        let mut catalog = ManifestCatalog::default();
        catalog.apply_manifest_commit(&ManifestCommit {
            observed_gc_generation: 0,
            manifest,
            tag: "latest".to_string(),
            holder_nodes: BTreeSet::from([1]),
        });

        assert!(image_available_locally("myapp", "latest", &catalog, &store).unwrap());
    }

    /// REG5: a locally-cached blob that got corrupted on disk means the
    /// image is not "available" — the deploy path must refetch, not serve
    /// truncated bytes.
    #[test]
    fn image_available_locally_false_when_a_cached_blob_is_corrupt() {
        let dir = tempfile::tempdir().unwrap();
        let store = BlobStore::new(dir.path());

        let (manifest, blobs) = valid_manifest("myapp");
        for (digest, content) in &blobs {
            write_valid_blob(&store, digest, content);
        }
        // Corrupt one layer's on-disk bytes.
        let victim = &manifest.layers[0].digest;
        std::fs::write(store.blob_path(victim), b"tampered").unwrap();

        let mut catalog = ManifestCatalog::default();
        catalog.apply_manifest_commit(&ManifestCommit {
            observed_gc_generation: 0,
            manifest,
            tag: "latest".to_string(),
            holder_nodes: BTreeSet::from([1]),
        });

        assert!(!image_available_locally("myapp", "latest", &catalog, &store).unwrap());
    }

    #[test]
    fn image_available_locally_false_when_not_in_catalog() {
        let dir = tempfile::tempdir().unwrap();
        let store = BlobStore::new(dir.path());
        let catalog = ManifestCatalog::default();

        assert!(!image_available_locally("myapp", "latest", &catalog, &store).unwrap());
    }

    /// REG1: without its own manifest blob a node cannot serve the
    /// manifest GET, so the image is not fully available.
    #[test]
    fn image_available_locally_false_when_manifest_blob_missing() {
        let dir = tempfile::tempdir().unwrap();
        let store = BlobStore::new(dir.path());

        let (manifest, blobs) = valid_manifest("myapp");
        // Config and layers present (valid), the manifest blob absent.
        let manifest_digest = manifest.digest.clone();
        for (digest, content) in &blobs {
            if digest != &manifest_digest {
                write_valid_blob(&store, digest, content);
            }
        }

        let mut catalog = ManifestCatalog::default();
        catalog.apply_manifest_commit(&ManifestCommit {
            observed_gc_generation: 0,
            manifest,
            tag: "latest".to_string(),
            holder_nodes: BTreeSet::from([1]),
        });

        assert!(!image_available_locally("myapp", "latest", &catalog, &store).unwrap());
    }

    #[test]
    fn image_available_locally_false_when_blobs_missing() {
        let dir = tempfile::tempdir().unwrap();
        let store = BlobStore::new(dir.path());

        let manifest = test_manifest("myapp");
        let mut catalog = ManifestCatalog::default();
        catalog.apply_manifest_commit(&ManifestCommit {
            observed_gc_generation: 0,
            manifest,
            tag: "latest".to_string(),
            holder_nodes: BTreeSet::from([1]),
        });

        // Don't write any blobs — they're missing
        assert!(!image_available_locally("myapp", "latest", &catalog, &store).unwrap());
    }

    /// Serve `body` at `GET /v2/{repo}/blobs/{digest}` on an ephemeral port,
    /// returning the base URL. Used to drive the real streaming pull path.
    async fn serve_blob(body: Vec<u8>) -> (String, tokio::task::JoinHandle<()>) {
        use axum::routing::get;
        let app = axum::Router::new().route(
            "/v2/{*rest}",
            get(move || {
                let body = body.clone();
                async move { body }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (format!("http://{addr}"), handle)
    }

    /// M11: a peer pull streams the blob to disk and commits it. The stored
    /// bytes are byte-identical and no upload temp is left behind.
    #[tokio::test]
    async fn pull_layer_streams_and_commits_a_valid_blob() {
        let dir = tempfile::tempdir().unwrap();
        let store = BlobStore::new(dir.path());
        let content = b"a realistic layer body streamed in".to_vec();
        let digest = compute_sha256(&content);

        let (base_url, server) = serve_blob(content.clone()).await;
        let peer = Peer {
            node_id: 2,
            base_url,
        };
        let client = reqwest::Client::new();

        pull_layer_from_peer(
            &peer,
            "myapp",
            &digest,
            &store,
            &client,
            PeerTransferLimits::default(),
        )
        .await
        .expect("valid blob should pull and commit");

        assert!(store.has_blob(&digest));
        assert_eq!(store.read_blob(&digest).unwrap(), content);
        // The uploads dir holds no leftover temps.
        let uploads = dir.path().join("uploads");
        let leftover = std::fs::read_dir(&uploads)
            .map(|rd| rd.count())
            .unwrap_or(0);
        assert_eq!(leftover, 0, "a committed pull must leave no upload temp");
        server.abort();
    }

    /// M11: a peer that serves bytes not matching the requested digest is
    /// rejected, and the streamed temp is dropped rather than committed.
    #[tokio::test]
    async fn pull_layer_rejects_a_digest_mismatch_and_cleans_up() {
        let dir = tempfile::tempdir().unwrap();
        let store = BlobStore::new(dir.path());
        // Ask for one digest, serve different bytes.
        let requested = compute_sha256(b"what we asked for");
        let (base_url, server) = serve_blob(b"something else entirely".to_vec()).await;
        let peer = Peer {
            node_id: 2,
            base_url,
        };
        let client = reqwest::Client::new();

        let err = pull_layer_from_peer(
            &peer,
            "myapp",
            &requested,
            &store,
            &client,
            PeerTransferLimits::default(),
        )
        .await
        .expect_err("a digest mismatch must be refused");
        assert!(matches!(err, PickleError::DigestMismatch { .. }));
        assert!(!store.has_blob(&requested));
        let uploads = dir.path().join("uploads");
        let leftover = std::fs::read_dir(&uploads)
            .map(|rd| rd.count())
            .unwrap_or(0);
        assert_eq!(leftover, 0, "a rejected pull must leave no upload temp");
        server.abort();
    }
}
