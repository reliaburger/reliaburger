//! Pull-through cache: upstream registry client and cache decisions
//! (Phase 12, slice D).
//!
//! External images (`docker.io`, `ghcr.io`, ECR, …) are fetched once,
//! stored in Pickle under a `cache/<host>/<repo>` repository, and
//! served to the rest of the cluster from there. The decision logic is
//! pure; the network side hides behind [`UpstreamRegistry`], so every
//! path tests without touching the internet.

use std::collections::HashMap;
use std::time::{Duration, SystemTime};

use crate::grill::image::{ImageMirrors, ImageReference};
use crate::grill::oci_pull::{
    BUFFERED_BLOB_READ, METADATA_READ, VerifiedImageManifest, VerifiedRoot,
    pull_verified_manifest_for_architecture, pull_verified_root, retry_registry_read,
};

use super::types::{Digest, LayerDescriptor, ManifestCatalog, PickleError};

/// Where cached copies of an upstream image live in the catalog:
/// `cache/<registry-host>/<repository>`. The prefix marks them as
/// upstream content — exempt from `require_signatures` (they were
/// never signable by us) and never confused with cluster-pushed
/// repositories.
pub fn cached_repository(image: &ImageReference) -> String {
    format!("cache/{}/{}", image.registry, image.repository)
}

/// What the catalog says about a cached upstream image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CacheState {
    /// Not cached — fetch from upstream.
    Miss,
    /// Cached and inside the recheck window — serve it.
    Fresh,
    /// Cached but the recheck window has passed: the tag may have
    /// moved upstream. Carries the cached manifest digest for the
    /// HEAD comparison.
    Stale(Digest),
}

/// The outcome of a staleness recheck against upstream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheDecision {
    /// The upstream digest matches the cache — serve the cached copy.
    Hit,
    /// The tag moved upstream — refetch and recommit.
    Refetch,
}

/// Pure cache-state decision from the catalog.
///
/// Freshness rides on the cached manifest's `pushed_at` (the commit
/// time of the cache fill): younger than `recheck` is `Fresh`, older
/// is `Stale` and the caller HEADs upstream. Mutable tags are the
/// whole problem here — `redis:7` moves — so there is no "cached
/// forever" state. (Digest-pinned references aren't special-cased:
/// image references parse as tags only; a pin would simply recheck
/// and always hit.)
pub fn decide(
    catalog: &ManifestCatalog,
    cached_repo: &str,
    tag: &str,
    now: SystemTime,
    recheck: Duration,
) -> CacheState {
    let Some(manifest) = catalog.get_manifest_by_tag(cached_repo, tag) else {
        return CacheState::Miss;
    };
    let age = now
        .duration_since(manifest.pushed_at)
        .unwrap_or(Duration::ZERO);
    if age < recheck {
        CacheState::Fresh
    } else {
        CacheState::Stale(manifest.digest.clone())
    }
}

/// For a stale entry: HEAD the upstream manifest digest and compare.
pub async fn refresh_or_refetch(
    upstream: &dyn UpstreamRegistry,
    image: &ImageReference,
    cached_digest: &Digest,
) -> Result<CacheDecision, PickleError> {
    let upstream_digest = upstream.head_manifest_digest(image).await?;
    if upstream_digest == *cached_digest {
        Ok(CacheDecision::Hit)
    } else {
        Ok(CacheDecision::Refetch)
    }
}

/// A manifest fetched from upstream, reduced to what the cache fill
/// needs: the manifest digest, the raw manifest bytes (stored as a
/// content-addressed blob so the cache can serve the manifest GET —
/// REG1), the config blob (content included — upstream returns it
/// alongside the manifest), and the layers.
#[derive(Debug, Clone)]
pub struct UpstreamManifest {
    pub digest: Digest,
    pub manifest_bytes: Vec<u8>,
    pub config: LayerDescriptor,
    pub config_bytes: Vec<u8>,
    pub layers: Vec<LayerDescriptor>,
}

/// A multi-platform image (an OCI index or Docker manifest list) fetched
/// from upstream: the raw index bytes, plus each runnable platform
/// manifest's descriptor (its platform recorded) and raw bytes. The platform
/// images' configs and layers stay upstream until a node of that platform
/// asks for them.
#[derive(Debug, Clone)]
pub struct UpstreamIndex {
    pub digest: Digest,
    pub media_type: String,
    pub index_bytes: Vec<u8>,
    pub manifests: Vec<(LayerDescriptor, Vec<u8>)>,
}

/// What an upstream tag names, before any platform is chosen.
#[derive(Debug, Clone)]
pub enum UpstreamRoot {
    /// A single-platform image.
    Image(UpstreamManifest),
    /// A multi-platform image.
    Index(UpstreamIndex),
}

/// Boxed future for [`UpstreamRegistry`] methods (`dyn`-safe trait).
pub type UpstreamFuture<'a, T> =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<T, PickleError>> + Send + 'a>>;

/// An upstream OCI registry, as much of it as the pull-through cache
/// needs. Two implementations: [`OciUpstream`] speaks the real OCI
/// Distribution protocol; the test mock scripts responses and counts
/// hits, so cache behaviour is provable with zero internet.
pub trait UpstreamRegistry: Send + Sync {
    /// The digest the tag currently points at (a HEAD, no body).
    fn head_manifest_digest<'a>(&'a self, image: &'a ImageReference) -> UpstreamFuture<'a, Digest>;

    /// The platform-resolved manifest plus its config blob.
    fn fetch_manifest<'a>(
        &'a self,
        image: &'a ImageReference,
    ) -> UpstreamFuture<'a, UpstreamManifest>;

    /// The manifest the reference names as it stands: an image with its
    /// config blob, or an index with its runnable platform manifests.
    fn fetch_root<'a>(&'a self, image: &'a ImageReference) -> UpstreamFuture<'a, UpstreamRoot>;

    /// One small blob read into memory: a cosign signature, a test fixture.
    /// Image layers go through [`Self::store_blob`] instead, which never holds
    /// a layer in memory (#2424).
    fn fetch_blob<'a>(
        &'a self,
        image: &'a ImageReference,
        layer: &'a LayerDescriptor,
    ) -> UpstreamFuture<'a, Vec<u8>>;

    /// One layer blob, written into `store` and published there only once
    /// its digest and size match `layer`.
    fn store_blob<'a>(
        &'a self,
        image: &'a ImageReference,
        layer: &'a LayerDescriptor,
        store: &'a super::store::BlobStore,
    ) -> UpstreamFuture<'a, ()> {
        Box::pin(async move {
            let bytes = self.fetch_blob(image, layer).await?;
            store.write_blob_async(bytes, layer.digest.clone()).await
        })
    }
}

/// Per-host credentials for upstream registries, resolved once at
/// startup. `lookup` maps a secret name to its plaintext (the Sesame
/// secret store in production; a closure in tests). Hosts without
/// credentials — or whose secret can't be resolved — fall back to
/// anonymous access.
pub fn resolve_credentials(
    registries: &[crate::config::node::ExternalRegistrySection],
    lookup: impl Fn(&str) -> Option<String>,
) -> HashMap<String, (String, String)> {
    let mut credentials = HashMap::new();
    for registry in registries {
        let (Some(username), Some(secret_name)) = (&registry.username, &registry.password_secret)
        else {
            continue;
        };
        if let Some(password) = lookup(secret_name) {
            credentials.insert(registry.host.clone(), (username.clone(), password));
        }
    }
    credentials
}

/// Build an upstream client with the registry trust and crypto settings.
fn build_client(
    protocol: oci_client::client::ClientProtocol,
) -> Result<oci_client::Client, String> {
    crate::grill::oci_pull::registry_client(protocol).map_err(|e| e.to_string())
}

/// The real upstream client, wrapping `oci_client`.
pub struct OciUpstream {
    architecture: String,
    /// The registry client, or why it couldn't be built. Each read returns
    /// the error rather than falling back to reqwest's own defaults.
    client: Result<oci_client::Client, String>,
    /// host → (username, password); anonymous when absent.
    credentials: HashMap<String, (String, String)>,
    /// Tried before the origin for digest-pinned images.
    mirrors: ImageMirrors,
    /// Every registry is plain HTTP (integration fixtures only).
    plain_http: bool,
}

impl OciUpstream {
    /// HTTPS client for real upstreams (Docker Hub, GHCR, ECR).
    pub fn new(credentials: HashMap<String, (String, String)>) -> Self {
        Self::with_protocol(credentials, oci_client::client::ClientProtocol::Https)
    }

    /// Plain-HTTP client — integration tests point this at an
    /// in-process registry standing in for the upstream.
    pub fn insecure_http(credentials: HashMap<String, (String, String)>) -> Self {
        Self::with_protocol(credentials, oci_client::client::ClientProtocol::Http)
    }

    fn with_protocol(
        credentials: HashMap<String, (String, String)>,
        protocol: oci_client::client::ClientProtocol,
    ) -> Self {
        let plain_http = matches!(protocol, oci_client::client::ClientProtocol::Http);
        Self {
            architecture: std::env::consts::ARCH.into(),
            client: build_client(protocol),
            credentials,
            mirrors: ImageMirrors::default(),
            plain_http,
        }
    }

    /// Try `mirrors` before an image's own registry for digest-pinned reads.
    /// Loopback mirrors use plain HTTP, like the runtime's direct pulls.
    pub fn with_mirrors(mut self, mirrors: ImageMirrors) -> Self {
        let loopback = mirrors.loopback_hosts();
        if !self.plain_http && !loopback.is_empty() {
            self.client = build_client(oci_client::client::ClientProtocol::HttpsExcept(loopback));
        }
        self.mirrors = mirrors;
        self
    }

    /// Select Linux images for the container node rather than the harness host.
    /// Accepts the Rust or OCI spelling of the supported x86-64/ARM64 targets.
    pub fn with_linux_architecture(mut self, architecture: &str) -> Result<Self, PickleError> {
        self.architecture = crate::grill::oci_pull::linux_architecture(architecture)
            .map_err(|error| PickleError::ReplicationFailed(error.to_string()))?
            .into();
        Ok(self)
    }

    fn client(&self) -> Result<&oci_client::Client, PickleError> {
        self.client
            .as_ref()
            .map_err(|e| PickleError::ReplicationFailed(format!("upstream client: {e}")))
    }

    fn auth_for(&self, host: &str) -> oci_client::secrets::RegistryAuth {
        match self.credentials.get(host) {
            Some((user, pass)) => {
                oci_client::secrets::RegistryAuth::Basic(user.clone(), pass.clone())
            }
            None => oci_client::secrets::RegistryAuth::Anonymous,
        }
    }

    fn oci_reference(image: &ImageReference) -> Result<oci_client::Reference, PickleError> {
        image
            .to_oci_reference()
            .map_err(|e| PickleError::ReplicationFailed(format!("bad upstream reference: {e}")))
    }
}

/// Whether a registry's answer means it has no such image (or won't show
/// it), rather than that it's in trouble. Docker Hub answers 401, not 404,
/// for a repository it doesn't have, so 401 and 403 count too.
fn registry_lacks_image(error: &oci_client::errors::OciDistributionError) -> bool {
    use oci_client::errors::{OciDistributionError, OciErrorCode};
    match error {
        OciDistributionError::UnauthorizedError { .. }
        | OciDistributionError::ImageManifestNotFoundError(_) => true,
        OciDistributionError::RegistryError { envelope, .. } => {
            !envelope.errors.is_empty()
                && envelope.errors.iter().all(|error| {
                    matches!(
                        error.code,
                        OciErrorCode::ManifestUnknown
                            | OciErrorCode::NameUnknown
                            | OciErrorCode::NotFound
                            | OciErrorCode::Unauthorized
                            | OciErrorCode::Denied
                    )
                })
        }
        OciDistributionError::ServerError { code, .. } => matches!(code, 401 | 403 | 404),
        _ => false,
    }
}

impl UpstreamRegistry for OciUpstream {
    fn head_manifest_digest<'a>(&'a self, image: &'a ImageReference) -> UpstreamFuture<'a, Digest> {
        Box::pin(async move {
            let reference = Self::oci_reference(image)?;
            let auth = self.auth_for(&image.registry);
            let client = self.client()?;
            let digest = retry_registry_read(METADATA_READ, || {
                client.fetch_manifest_digest(&reference, &auth)
            })
            .await
            .map_err(|e| {
                if registry_lacks_image(&e) {
                    PickleError::UpstreamImageMissing(format!(
                        "{} has no {}, or won't show it to this node ({e})",
                        image.registry,
                        image.full_reference()
                    ))
                } else {
                    PickleError::ReplicationFailed(format!(
                        "upstream HEAD {} failed: {e}",
                        image.full_reference()
                    ))
                }
            })?;
            Digest::new(&digest)
                .map_err(|e| PickleError::ReplicationFailed(format!("upstream digest: {e}")))
        })
    }

    fn fetch_manifest<'a>(
        &'a self,
        image: &'a ImageReference,
    ) -> UpstreamFuture<'a, UpstreamManifest> {
        Box::pin(async move {
            if let Some(mirror) = self.mirrors.mirror_for(image) {
                match self.fetch_manifest_from(&mirror).await {
                    Ok(manifest) => return Ok(manifest),
                    Err(error) => report_mirror_failure(image, &mirror, &error),
                }
            }
            self.fetch_manifest_from(image).await
        })
    }

    fn fetch_root<'a>(&'a self, image: &'a ImageReference) -> UpstreamFuture<'a, UpstreamRoot> {
        Box::pin(async move {
            if let Some(mirror) = self.mirrors.mirror_for(image) {
                match self.fetch_root_from(&mirror).await {
                    Ok(root) => return Ok(root),
                    Err(error) => report_mirror_failure(image, &mirror, &error),
                }
            }
            self.fetch_root_from(image).await
        })
    }

    fn fetch_blob<'a>(
        &'a self,
        image: &'a ImageReference,
        layer: &'a LayerDescriptor,
    ) -> UpstreamFuture<'a, Vec<u8>> {
        Box::pin(async move {
            if let Some(mirror) = self.mirrors.mirror_for(image) {
                match self.fetch_blob_from(&mirror, layer).await {
                    Ok(bytes) => return Ok(bytes),
                    Err(error) => report_mirror_failure(image, &mirror, &error),
                }
            }
            self.fetch_blob_from(image, layer).await
        })
    }

    fn store_blob<'a>(
        &'a self,
        image: &'a ImageReference,
        layer: &'a LayerDescriptor,
        store: &'a super::store::BlobStore,
    ) -> UpstreamFuture<'a, ()> {
        Box::pin(async move {
            if let Some(mirror) = self.mirrors.mirror_for(image) {
                match self.store_blob_from(&mirror, layer, store).await {
                    Ok(()) => return Ok(()),
                    Err(error) => report_mirror_failure(image, &mirror, &error),
                }
            }
            self.store_blob_from(image, layer, store).await
        })
    }
}

fn report_mirror_failure(image: &ImageReference, mirror: &ImageReference, error: &PickleError) {
    crate::diag!(
        "warning: mirror {} failed for {}: {error}; falling back to {}",
        mirror.registry,
        image.full_reference(),
        image.registry
    );
}

impl OciUpstream {
    /// Read and verify `image`'s platform manifest and config from its registry.
    async fn fetch_manifest_from(
        &self,
        image: &ImageReference,
    ) -> Result<UpstreamManifest, PickleError> {
        let reference = Self::oci_reference(image)?;
        let auth = self.auth_for(&image.registry);
        let client = self.client()?;
        let verified = retry_registry_read(METADATA_READ, || {
            pull_verified_manifest_for_architecture(client, &reference, &auth, &self.architecture)
        })
        .await
        .map_err(|e| {
            PickleError::ReplicationFailed(format!(
                "upstream manifest {} failed: {e}",
                image.full_reference()
            ))
        })?;
        upstream_manifest(verified)
    }

    /// Read and verify what `image` names in its registry, index or image.
    async fn fetch_root_from(&self, image: &ImageReference) -> Result<UpstreamRoot, PickleError> {
        let reference = Self::oci_reference(image)?;
        let auth = self.auth_for(&image.registry);
        let client = self.client()?;
        let root = retry_registry_read(METADATA_READ, || {
            pull_verified_root(client, &reference, &auth)
        })
        .await
        .map_err(|e| {
            PickleError::ReplicationFailed(format!(
                "upstream manifest {} failed: {e}",
                image.full_reference()
            ))
        })?;
        let index = match root {
            VerifiedRoot::Image(verified) => {
                return Ok(UpstreamRoot::Image(upstream_manifest(*verified)?));
            }
            VerifiedRoot::Index(index) => index,
        };
        let manifests = index
            .manifests
            .into_iter()
            .map(|(entry, bytes)| {
                let descriptor = LayerDescriptor {
                    digest: upstream_digest(&entry.digest)?,
                    size: bytes.len() as u64,
                    media_type: entry.media_type,
                    // The same spelling a pushed index records.
                    platform: entry.platform.map(|platform| match platform.variant {
                        Some(variant) => {
                            format!("{}/{}/{variant}", platform.os, platform.architecture)
                        }
                        None => format!("{}/{}", platform.os, platform.architecture),
                    }),
                };
                Ok((descriptor, bytes))
            })
            .collect::<Result<Vec<_>, PickleError>>()?;
        Ok(UpstreamRoot::Index(UpstreamIndex {
            digest: upstream_digest(&index.digest)?,
            media_type: index.media_type,
            index_bytes: index.index_bytes,
            manifests,
        }))
    }
}

fn upstream_digest(digest: &str) -> Result<Digest, PickleError> {
    Digest::new(digest)
        .map_err(|e| PickleError::ReplicationFailed(format!("upstream digest {digest}: {e}")))
}

/// The cache's view of a verified upstream image manifest.
fn upstream_manifest(verified: VerifiedImageManifest) -> Result<UpstreamManifest, PickleError> {
    let manifest = verified.manifest;
    let digest = verified.digest;
    let config_bytes = verified.config_bytes;
    let manifest_bytes = verified.manifest_bytes;
    let config = LayerDescriptor {
        digest: Digest::new(&manifest.config.digest)
            .map_err(|e| PickleError::ReplicationFailed(format!("upstream config digest: {e}")))?,
        size: config_bytes.len() as u64,
        media_type: manifest.config.media_type.clone(),
        platform: None,
    };
    let layers = manifest
        .layers
        .iter()
        .map(|layer| {
            Ok(LayerDescriptor {
                digest: Digest::new(&layer.digest).map_err(|e| {
                    PickleError::ReplicationFailed(format!("upstream layer digest: {e}"))
                })?,
                size: layer.size as u64,
                media_type: layer.media_type.clone(),
                platform: None,
            })
        })
        .collect::<Result<Vec<_>, PickleError>>()?;

    let digest = Digest::new(&digest)
        .map_err(|e| PickleError::ReplicationFailed(format!("upstream manifest digest: {e}")))?;

    Ok(UpstreamManifest {
        digest,
        manifest_bytes,
        config,
        config_bytes,
        layers,
    })
}

/// The largest blob [`UpstreamRegistry::fetch_blob`] reads into memory.
/// Signatures are a few kilobytes; layers go to a blob store instead.
pub const MAX_BUFFERED_BLOB: u64 = 64 << 20;

impl OciUpstream {
    /// The registry descriptor for `layer`, refusing a size OCI can't express.
    fn descriptor(
        layer: &LayerDescriptor,
    ) -> Result<oci_client::manifest::OciDescriptor, PickleError> {
        let size = i64::try_from(layer.size).map_err(|_| {
            PickleError::ReplicationFailed(format!(
                "upstream layer size is out of range for {}",
                layer.digest
            ))
        })?;
        Ok(oci_client::manifest::OciDescriptor {
            digest: layer.digest.as_str().to_string(),
            media_type: layer.media_type.clone(),
            size,
            ..Default::default()
        })
    }

    /// Read one small blob from `image`'s registry into memory, checking its
    /// advertised size, which may be at most [`MAX_BUFFERED_BLOB`].
    async fn fetch_blob_from(
        &self,
        image: &ImageReference,
        layer: &LayerDescriptor,
    ) -> Result<Vec<u8>, PickleError> {
        let reference = Self::oci_reference(image)?;
        let descriptor = Self::descriptor(layer)?;
        if layer.size > MAX_BUFFERED_BLOB {
            return Err(PickleError::ReplicationFailed(format!(
                "upstream blob {} is {} bytes, more than the {MAX_BUFFERED_BLOB} read into memory",
                layer.digest, layer.size
            )));
        }
        let client = self.client()?;
        let bytes = retry_registry_read(BUFFERED_BLOB_READ, || async {
            // Each attempt owns an empty buffer; partial responses cannot leak
            // into the next attempt. The size was bounded above.
            let mut bytes = Vec::with_capacity(layer.size as usize);
            client
                .pull_blob(&reference, &descriptor, &mut bytes)
                .await?;
            Ok(bytes)
        })
        .await
        .map_err(|e| {
            PickleError::ReplicationFailed(format!("upstream blob {} failed: {e}", layer.digest))
        })?;
        if bytes.len() as u64 != layer.size {
            return Err(PickleError::ReplicationFailed(format!(
                "upstream layer size mismatch for {}: expected {}, received {}",
                layer.digest,
                layer.size,
                bytes.len(),
            )));
        }
        Ok(bytes)
    }

    /// Stream one layer from `image`'s registry into `store` (#2424).
    async fn store_blob_from(
        &self,
        image: &ImageReference,
        layer: &LayerDescriptor,
        store: &super::store::BlobStore,
    ) -> Result<(), PickleError> {
        let reference = Self::oci_reference(image)?;
        let descriptor = Self::descriptor(layer)?;
        let client = self.client()?;
        crate::grill::oci_pull::pull_layer_to_store(client, &reference, &descriptor, store)
            .await
            .map_err(|error| match error {
                crate::grill::oci_pull::LayerPullError::Store(error) => error,
                other => PickleError::ReplicationFailed(format!("upstream {other}")),
            })
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pickle::types::{ImageManifest, ManifestCommit};
    use std::collections::BTreeSet;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn digest(i: u64) -> Digest {
        Digest::new(&format!("sha256:{i:064x}")).unwrap()
    }

    fn layer(i: u64, size: u64) -> LayerDescriptor {
        LayerDescriptor {
            digest: digest(i),
            size,
            media_type: "application/vnd.oci.image.layer.v1.tar+gzip".to_string(),
            platform: None,
        }
    }

    /// A catalog holding one cached image committed at `pushed_at`.
    fn cached_catalog(repo: &str, pushed_at: SystemTime) -> ManifestCatalog {
        let manifest = ImageManifest {
            digest: digest(99),
            config: layer(1, 24),
            layers: vec![layer(2, 100)],
            repository: repo.to_string(),
            tags: BTreeSet::new(),
            total_size: 100,
            pushed_at,
            pushed_by: 1,
            signature: None,
        };
        let mut catalog = ManifestCatalog::default();
        catalog.apply_manifest_commit(&ManifestCommit {
            observed_gc_generation: 0,
            manifest,
            tag: "7".to_string(),
            holder_nodes: BTreeSet::from([1]),
        });
        catalog
    }

    /// Scripted upstream with hit counters.
    struct MockUpstream {
        digest: Digest,
        pub heads: AtomicUsize,
    }

    impl UpstreamRegistry for MockUpstream {
        fn head_manifest_digest<'a>(
            &'a self,
            _image: &'a ImageReference,
        ) -> UpstreamFuture<'a, Digest> {
            self.heads.fetch_add(1, Ordering::SeqCst);
            let digest = self.digest.clone();
            Box::pin(async move { Ok(digest) })
        }

        fn fetch_manifest<'a>(
            &'a self,
            _image: &'a ImageReference,
        ) -> UpstreamFuture<'a, UpstreamManifest> {
            unimplemented!("not used by these tests")
        }

        fn fetch_root<'a>(
            &'a self,
            _image: &'a ImageReference,
        ) -> UpstreamFuture<'a, UpstreamRoot> {
            unimplemented!("not used by these tests")
        }

        fn fetch_blob<'a>(
            &'a self,
            _image: &'a ImageReference,
            _layer: &'a LayerDescriptor,
        ) -> UpstreamFuture<'a, Vec<u8>> {
            unimplemented!("not used by these tests")
        }
    }

    const RECHECK: Duration = Duration::from_secs(3600);

    #[test]
    fn cache_decision_miss_when_absent() {
        let catalog = ManifestCatalog::default();
        let state = decide(
            &catalog,
            "cache/docker.io/library/redis",
            "7",
            SystemTime::UNIX_EPOCH,
            RECHECK,
        );
        assert_eq!(state, CacheState::Miss);
    }

    #[test]
    fn cache_decision_hit_when_fresh() {
        let cached_at = SystemTime::UNIX_EPOCH + Duration::from_secs(1000);
        let catalog = cached_catalog("cache/docker.io/library/redis", cached_at);

        // 30 minutes later: inside the hour window.
        let now = cached_at + Duration::from_secs(1800);
        let state = decide(&catalog, "cache/docker.io/library/redis", "7", now, RECHECK);
        assert_eq!(state, CacheState::Fresh);
    }

    #[test]
    fn cache_decision_stale_after_recheck_window() {
        let cached_at = SystemTime::UNIX_EPOCH + Duration::from_secs(1000);
        let catalog = cached_catalog("cache/docker.io/library/redis", cached_at);

        let now = cached_at + Duration::from_secs(7200);
        let state = decide(&catalog, "cache/docker.io/library/redis", "7", now, RECHECK);
        assert_eq!(state, CacheState::Stale(digest(99)));
    }

    #[tokio::test]
    async fn stale_with_same_upstream_digest_is_a_hit() {
        let upstream = MockUpstream {
            digest: digest(99),
            heads: AtomicUsize::new(0),
        };
        let image = ImageReference::parse("redis:7").unwrap();

        let decision = refresh_or_refetch(&upstream, &image, &digest(99))
            .await
            .unwrap();
        assert_eq!(decision, CacheDecision::Hit);
        assert_eq!(upstream.heads.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn stale_with_new_upstream_digest_refetches() {
        let upstream = MockUpstream {
            digest: digest(123),
            heads: AtomicUsize::new(0),
        };
        let image = ImageReference::parse("redis:7").unwrap();

        let decision = refresh_or_refetch(&upstream, &image, &digest(99))
            .await
            .unwrap();
        assert_eq!(decision, CacheDecision::Refetch);
    }

    /// A plain-HTTP registry on loopback whose every manifest read
    /// answers `status` with `body`, standing in for Docker Hub asked about
    /// a repository it doesn't have.
    async fn registry_answering(status: u16, body: &'static str) -> String {
        use axum::{Router, http::StatusCode, routing::get};
        let status = StatusCode::from_u16(status).unwrap();
        let app = Router::new()
            .route("/v2/", get(|| async { "{}" }))
            .fallback(move || async move {
                (
                    status,
                    [("content-type", "application/json")],
                    body.to_string(),
                )
            });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        address.to_string()
    }

    /// #2145: Docker Hub answers 401 for a repository it doesn't have, and
    /// a registry answers 404 for a tag it doesn't have. Both mean "no such
    /// image", which the apply reports as the caller's mistake rather than a
    /// registry that's down.
    #[tokio::test]
    async fn a_registry_that_refuses_or_lacks_the_image_says_it_is_missing() {
        let upstream = OciUpstream::insecure_http(HashMap::new());
        let cases = [
            (
                401,
                r#"{"errors":[{"code":"UNAUTHORIZED","message":"no"}]}"#,
            ),
            (
                404,
                r#"{"errors":[{"code":"MANIFEST_UNKNOWN","message":"no"}]}"#,
            ),
            (
                404,
                r#"{"errors":[{"code":"NAME_UNKNOWN","message":"no"}]}"#,
            ),
            (404, "not json"),
        ];
        for (status, body) in cases {
            let address = registry_answering(status, body).await;
            let image = ImageReference::parse(&format!("{address}/burger:v1")).unwrap();
            let error = upstream.head_manifest_digest(&image).await.unwrap_err();
            assert!(
                matches!(error, PickleError::UpstreamImageMissing(_)),
                "{status} {body}: {error:?}"
            );
        }
    }

    /// A registry in trouble isn't a missing image: the apply may still
    /// bind from the cache, and the error says to try again.
    #[tokio::test]
    async fn a_registry_error_that_is_not_about_the_image_is_not_missing() {
        let upstream = OciUpstream::insecure_http(HashMap::new());
        let address =
            registry_answering(400, r#"{"errors":[{"code":"UNSUPPORTED","message":"no"}]}"#).await;
        let image = ImageReference::parse(&format!("{address}/burger:v1")).unwrap();
        let error = upstream.head_manifest_digest(&image).await.unwrap_err();
        assert!(
            matches!(error, PickleError::ReplicationFailed(_)),
            "{error:?}"
        );
    }

    #[test]
    fn cached_repository_naming() {
        let image = ImageReference::parse("redis:7").unwrap();
        assert_eq!(cached_repository(&image), "cache/docker.io/library/redis");

        let image = ImageReference::parse("ghcr.io/org/app:v1").unwrap();
        assert_eq!(cached_repository(&image), "cache/ghcr.io/org/app");
    }

    #[test]
    fn credentials_resolved_from_secret() {
        use crate::config::node::ExternalRegistrySection;
        let registries = vec![
            ExternalRegistrySection {
                host: "ghcr.io".to_string(),
                username: Some("bot".to_string()),
                password_secret: Some("ghcr-token".to_string()),
            },
            ExternalRegistrySection {
                host: "docker.io".to_string(),
                username: None,
                password_secret: None,
            },
            ExternalRegistrySection {
                host: "registry.example.com".to_string(),
                username: Some("ci".to_string()),
                password_secret: Some("missing-secret".to_string()),
            },
        ];

        let creds = resolve_credentials(&registries, |name| {
            (name == "ghcr-token").then(|| "s3cret".to_string())
        });

        assert_eq!(
            creds.get("ghcr.io"),
            Some(&("bot".to_string(), "s3cret".to_string()))
        );
        // No credentials configured → anonymous.
        assert!(!creds.contains_key("docker.io"));
        // Unresolvable secret → anonymous, not an error.
        assert!(!creds.contains_key("registry.example.com"));
    }
}
