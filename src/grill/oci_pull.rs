//! Bound upstream reads and verify OCI digests before either cache publishes them.

use oci_client::client::{Certificate, CertificateEncoding, ClientConfig, ClientProtocol};
use oci_client::errors::OciDistributionError;
use oci_client::manifest::{
    IMAGE_MANIFEST_LIST_MEDIA_TYPE, IMAGE_MANIFEST_MEDIA_TYPE, ImageIndexEntry,
    OCI_IMAGE_INDEX_MEDIA_TYPE, OCI_IMAGE_MEDIA_TYPE, OciImageIndex, OciImageManifest, OciManifest,
    Versioned,
};
use oci_client::secrets::RegistryAuth;
use oci_client::{Client, Reference};
use sha2::{Digest, Sha256};
use std::time::Duration;

const MEDIA_TYPES: &[&str] = &[
    OCI_IMAGE_MEDIA_TYPE,
    IMAGE_MANIFEST_MEDIA_TYPE,
    OCI_IMAGE_INDEX_MEDIA_TYPE,
    IMAGE_MANIFEST_LIST_MEDIA_TYPE,
];

/// The configuration every upstream registry client is built from.
///
/// oci-client builds its own reqwest client and offers no builder hook, so
/// this pins what its config exposes: trust is the Mozilla root list the
/// binary ships, not the host's store that reqwest 0.13 defaults to. The
/// default platform resolver stays unused: we pick platforms ourselves.
pub(crate) fn registry_client_config(protocol: ClientProtocol) -> ClientConfig {
    ClientConfig {
        protocol,
        tls_certs_only: bundled_roots(),
        ..Default::default()
    }
}

/// Build the client every upstream registry read goes through.
///
/// Errors instead of using `Client::new`, which quietly falls back to a bare
/// reqwest client with reqwest's own trust and crypto defaults.
pub(crate) fn registry_client(protocol: ClientProtocol) -> Result<Client, OciDistributionError> {
    // reqwest asks rustls for the process provider before its aws-lc
    // fallback. Installing ring fails harmlessly once one is in place.
    let _ = crate::tls_provider::ring().install_default();
    Client::try_from(registry_client_config(protocol))
}

/// The Mozilla root programme as shipped in `webpki-root-certs`.
fn bundled_roots() -> Vec<Certificate> {
    webpki_root_certs::TLS_SERVER_ROOT_CERTS
        .iter()
        .map(|der| Certificate {
            encoding: CertificateEncoding::Der,
            data: der.to_vec(),
        })
        .collect()
}

/// Platform-resolved metadata and the exact bytes authenticated by its digests.
pub(crate) struct VerifiedImageManifest {
    pub(crate) manifest: OciImageManifest,
    pub(crate) manifest_bytes: Vec<u8>,
    pub(crate) digest: String,
    pub(crate) config_bytes: Vec<u8>,
    /// The index the reference named, when it named one rather than the
    /// platform manifest itself, verified against the reference's digest.
    pub(crate) index_bytes: Option<Vec<u8>>,
}

fn invalid(message: impl Into<String>) -> OciDistributionError {
    OciDistributionError::GenericError(Some(message.into()))
}

/// Check that `bytes` hash to `expected` and, when a descriptor gives one, have its size.
pub(crate) fn verify(
    bytes: &[u8],
    expected: &str,
    size: Option<i64>,
) -> Result<(), OciDistributionError> {
    let actual = format!("sha256:{}", hex::encode(Sha256::digest(bytes)));
    if actual != expected {
        return Err(invalid(format!(
            "upstream content digest mismatch: expected {expected}, received {actual}"
        )));
    }
    if let Some(size) = size
        && u64::try_from(size).ok() != Some(bytes.len() as u64)
    {
        return Err(invalid(format!(
            "upstream descriptor size mismatch for {expected}: expected {size}, received {}",
            bytes.len()
        )));
    }
    Ok(())
}

/// Parse a manifest or index of a media type Reliaburger runs.
pub(crate) fn parse_manifest(bytes: &[u8]) -> Result<OciManifest, OciDistributionError> {
    let versioned: Versioned = serde_json::from_slice(bytes)
        .map_err(|e| OciDistributionError::VersionedParsingError(e.to_string()))?;
    if versioned.schema_version != 2 {
        return Err(OciDistributionError::UnsupportedSchemaVersionError(
            versioned.schema_version,
        ));
    }
    if let Some(media_type) = versioned.media_type
        && !MEDIA_TYPES.contains(&media_type.as_str())
    {
        return Err(OciDistributionError::UnsupportedMediaTypeError(media_type));
    }
    serde_json::from_slice(bytes)
        .map_err(|e| OciDistributionError::ManifestParsingError(e.to_string()))
}

/// Fetch and verify a pinned root, its selected platform manifest and config.
/// Callers bound the complete operation with their existing read deadline.
pub(crate) async fn pull_verified_manifest(
    client: &Client,
    reference: &Reference,
    auth: &RegistryAuth,
) -> Result<VerifiedImageManifest, OciDistributionError> {
    pull_verified_manifest_for_architecture(client, reference, auth, std::env::consts::ARCH).await
}

/// Normalise the advertised release targets to their Linux OCI architecture names.
pub(crate) fn linux_architecture(architecture: &str) -> Result<&'static str, OciDistributionError> {
    match architecture {
        "x86_64" | "amd64" => Ok("amd64"),
        "aarch64" | "arm64" => Ok("arm64"),
        _ => Err(invalid(format!(
            "unsupported Linux container architecture: {architecture}"
        ))),
    }
}

/// Verify an image for the target container host, independently of the client's OS.
pub(crate) async fn pull_verified_manifest_for_architecture(
    client: &Client,
    reference: &Reference,
    auth: &RegistryAuth,
    architecture: &str,
) -> Result<VerifiedImageManifest, OciDistributionError> {
    let architecture = linux_architecture(architecture)?;
    // Headers are registry assertions, not evidence of the bytes received.
    let (manifest_bytes, _) = client
        .pull_manifest_raw(reference, auth, MEDIA_TYPES)
        .await?;
    let mut manifest_bytes = manifest_bytes.to_vec();
    if let Some(expected) = reference.digest() {
        verify(&manifest_bytes, expected, None)?;
    }
    let mut index_bytes = None;
    let manifest = match parse_manifest(&manifest_bytes)? {
        OciManifest::Image(manifest) => manifest,
        OciManifest::ImageIndex(index) => {
            let descriptor = platform_descriptor(&index, architecture)?;
            let digest = descriptor.digest.clone();
            let child_reference = Reference::with_digest(
                reference.registry().to_owned(),
                reference.repository().to_owned(),
                digest,
            );
            let (child_bytes, _) = client
                .pull_manifest_raw(&child_reference, auth, MEDIA_TYPES)
                .await?;
            verify(&child_bytes, &descriptor.digest, Some(descriptor.size))?;
            index_bytes = Some(std::mem::replace(&mut manifest_bytes, child_bytes.to_vec()));
            match parse_manifest(&manifest_bytes)? {
                OciManifest::Image(manifest) => manifest,
                OciManifest::ImageIndex(_) => {
                    return Err(invalid(
                        "upstream platform descriptor refers to another index",
                    ));
                }
            }
        }
    };
    let mut verified = verified_image(client, reference, manifest_bytes, manifest).await?;
    verified.index_bytes = index_bytes;
    Ok(verified)
}

/// The index entry for `linux/{architecture}`, where `architecture` is
/// already an OCI name (see [`linux_architecture`]). An index without one is
/// `ImageManifestNotFoundError`, which nothing else here returns: oci-client
/// raises it only from the platform resolver we don't use.
pub(crate) fn platform_descriptor<'a>(
    index: &'a OciImageIndex,
    architecture: &str,
) -> Result<&'a ImageIndexEntry, OciDistributionError> {
    index
        .manifests
        .iter()
        .find(|entry| {
            entry.platform.as_ref().is_some_and(|platform| {
                // oci-client 0.18 parses these into enums; compare their
                // OCI spellings so the match stays exactly what it was.
                platform.os.to_string() == "linux"
                    && platform.architecture.to_string() == architecture
            })
        })
        .ok_or_else(|| {
            OciDistributionError::ImageManifestNotFoundError(format!(
                "upstream index has no manifest for linux/{architecture}"
            ))
        })
}

/// The layer media types a node can unpack: a tar, compressed with gzip or
/// zstd or not at all, in OCI's spelling and Docker's.
pub(crate) const LAYER_MEDIA_TYPES: &[&str] = &[
    "application/vnd.oci.image.layer.v1.tar",
    "application/vnd.oci.image.layer.v1.tar+gzip",
    "application/vnd.oci.image.layer.v1.tar+zstd",
    "application/vnd.docker.image.rootfs.diff.tar.gzip",
];

/// Refuse an image whose layers no node can unpack, naming the first media
/// type that isn't one of [`LAYER_MEDIA_TYPES`] (#2465).
pub(crate) fn check_layer_media_types(
    manifest: &OciImageManifest,
) -> Result<(), OciDistributionError> {
    match manifest
        .layers
        .iter()
        .find(|layer| !LAYER_MEDIA_TYPES.contains(&layer.media_type.as_str()))
    {
        Some(layer) => Err(invalid(format!(
            "layer {} has media type {}, which no node can unpack: \
             rebuild the image with gzip, zstd or uncompressed layers",
            layer.digest, layer.media_type
        ))),
        None => Ok(()),
    }
}

/// Refuse negative layer sizes and totals that overflow cache accounting.
pub(crate) fn check_layer_sizes(manifest: &OciImageManifest) -> Result<(), OciDistributionError> {
    manifest.layers.iter().try_fold(0_u64, |total, layer| {
        let size = u64::try_from(layer.size)
            .map_err(|_| invalid(format!("negative upstream layer size for {}", layer.digest)))?;
        total
            .checked_add(size)
            .ok_or_else(|| invalid("upstream layer sizes overflow cache accounting"))
    })?;
    Ok(())
}

/// Check an image manifest's layer sizes, then fetch and verify its config.
/// `manifest_bytes` must already be verified against the digest that names them.
async fn verified_image(
    client: &Client,
    reference: &Reference,
    manifest_bytes: Vec<u8>,
    manifest: OciImageManifest,
) -> Result<VerifiedImageManifest, OciDistributionError> {
    // Cache accounting sums layer lengths as u64. Validate before any cast,
    // allocation or publication, even when the raw manifest digest is valid.
    check_layer_sizes(&manifest)?;
    let mut config_bytes = Vec::new();
    client
        .pull_blob(reference, &manifest.config, &mut config_bytes)
        .await?;
    verify(
        &config_bytes,
        &manifest.config.digest,
        Some(manifest.config.size),
    )?;
    std::str::from_utf8(&config_bytes)
        .map_err(|e| invalid(format!("upstream configuration is not UTF-8: {e}")))?;
    Ok(VerifiedImageManifest {
        digest: format!("sha256:{}", hex::encode(Sha256::digest(&manifest_bytes))),
        manifest,
        manifest_bytes,
        config_bytes,
        index_bytes: None,
    })
}

/// The most platform manifests an upstream index may name. Real indexes list
/// a dozen or so (platforms plus attestations); the cap stops a hostile index
/// from turning one pull into thousands of requests.
const MAX_INDEX_ENTRIES: usize = 256;

/// An image index and the platform manifests it names that Reliaburger can
/// run, every byte verified against the digest that names it.
pub(crate) struct VerifiedImageIndex {
    pub(crate) digest: String,
    pub(crate) media_type: String,
    pub(crate) index_bytes: Vec<u8>,
    /// Each `linux/amd64` or `linux/arm64` entry and its manifest's raw bytes.
    /// Other platforms and attestations stay upstream: no node can run them.
    pub(crate) manifests: Vec<(ImageIndexEntry, Vec<u8>)>,
}

/// What a reference names upstream, before any platform is chosen.
pub(crate) enum VerifiedRoot {
    Image(Box<VerifiedImageManifest>),
    Index(VerifiedImageIndex),
}

/// Fetch and verify the manifest a reference names as it stands: one image,
/// or an index with the runnable platform manifests it pins. Unlike
/// [`pull_verified_manifest_for_architecture`], nothing picks a platform, so
/// a cache can keep the index and let each node choose its own.
pub(crate) async fn pull_verified_root(
    client: &Client,
    reference: &Reference,
    auth: &RegistryAuth,
) -> Result<VerifiedRoot, OciDistributionError> {
    let (index_bytes, _) = client
        .pull_manifest_raw(reference, auth, MEDIA_TYPES)
        .await?;
    let index_bytes = index_bytes.to_vec();
    if let Some(expected) = reference.digest() {
        verify(&index_bytes, expected, None)?;
    }
    let index = match parse_manifest(&index_bytes)? {
        OciManifest::Image(manifest) => {
            return Ok(VerifiedRoot::Image(Box::new(
                verified_image(client, reference, index_bytes, manifest).await?,
            )));
        }
        OciManifest::ImageIndex(index) => index,
    };
    if index.manifests.len() > MAX_INDEX_ENTRIES {
        return Err(invalid(format!(
            "upstream index names {} manifests, more than {MAX_INDEX_ENTRIES}",
            index.manifests.len()
        )));
    }
    let mut manifests = Vec::new();
    for entry in index.manifests {
        let runnable = entry.platform.as_ref().is_some_and(|platform| {
            platform.os.to_string() == "linux"
                && linux_architecture(&platform.architecture.to_string()).is_ok()
        });
        if !runnable {
            continue;
        }
        let child_reference = Reference::with_digest(
            reference.registry().to_owned(),
            reference.repository().to_owned(),
            entry.digest.clone(),
        );
        let (bytes, _) = client
            .pull_manifest_raw(&child_reference, auth, MEDIA_TYPES)
            .await?;
        verify(&bytes, &entry.digest, Some(entry.size))?;
        manifests.push((entry, bytes.to_vec()));
    }
    Ok(VerifiedRoot::Index(VerifiedImageIndex {
        digest: format!("sha256:{}", hex::encode(Sha256::digest(&index_bytes))),
        media_type: index
            .media_type
            .unwrap_or_else(|| OCI_IMAGE_INDEX_MEDIA_TYPE.to_string()),
        index_bytes,
        manifests,
    }))
}

/// How long one registry read may take, and how long all its attempts may take together.
///
/// A slow CDN edge can stall one connection while a fresh one answers at
/// once, so a stalled attempt is abandoned at `attempt` and retried. `total`
/// still bounds the whole read, so a registry that never answers cannot hold a
/// pull open indefinitely.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RegistryReadBudget {
    /// Ceiling on one attempt, including every request the attempt makes.
    pub(crate) attempt: Duration,
    /// Ceiling on every attempt plus the backoff between them.
    pub(crate) total: Duration,
}

/// HEAD, manifest and configuration reads: a few small responses per attempt.
pub(crate) const METADATA_READ: RegistryReadBudget = RegistryReadBudget {
    attempt: Duration::from_secs(30),
    total: Duration::from_secs(120),
};

/// A blob read into memory whole: a cosign signature, or a test fixture.
/// Layers on their way to a blob store go through [`pull_layer_to_store`].
pub(crate) const BUFFERED_BLOB_READ: RegistryReadBudget = RegistryReadBudget {
    attempt: Duration::from_secs(120),
    total: Duration::from_secs(360),
};

/// Attempts per read, the first included.
const MAX_ATTEMPTS: u32 = 4;

/// Whether a failed read may succeed if repeated: rate limits, gateway and
/// service errors, and connections or response streams that broke. Denials,
/// missing content and malformed or corrupt responses are terminal.
fn is_transient(error: &OciDistributionError) -> bool {
    use oci_client::errors::OciErrorCode;
    match error {
        OciDistributionError::RegistryError { envelope, .. } => {
            !envelope.errors.is_empty()
                && envelope
                    .errors
                    .iter()
                    .all(|error| error.code == OciErrorCode::Toomanyrequests)
        }
        OciDistributionError::ServerError { code, .. } => {
            matches!(code, 408 | 429 | 500 | 502 | 503 | 504)
        }
        OciDistributionError::RequestError(error) => {
            // Manifest parsing and layer digest checks happen separately. Reqwest
            // decode errors here include interrupted response-byte streams.
            error.is_connect()
                || error.is_request()
                || error.is_timeout()
                || error.is_body()
                || error.is_decode()
                || matches!(
                    error.status().map(|status| status.as_u16()),
                    Some(408 | 429 | 500 | 502 | 503 | 504)
                )
        }
        _ => false,
    }
}

/// Retry transient registry reads with jittered exponential backoff.
///
/// Each attempt gets `budget.attempt`; all attempts share `budget.total`. The
/// closure builds a fresh future per attempt, so a partial response from an
/// abandoned attempt never reaches the next one.
pub(crate) async fn retry_registry_read<T, F>(
    budget: RegistryReadBudget,
    mut read: impl FnMut() -> F,
) -> oci_client::errors::Result<T>
where
    F: std::future::Future<Output = oci_client::errors::Result<T>>,
{
    use tokio::time::{Instant, sleep_until, timeout_at};

    let deadline = Instant::now() + budget.total;
    let mut attempt = 0;
    loop {
        attempt += 1;
        let attempt_deadline = (Instant::now() + budget.attempt).min(deadline);
        let error = match timeout_at(attempt_deadline, read()).await {
            Ok(Ok(value)) => return Ok(value),
            Ok(Err(error)) if is_transient(&error) => error,
            Ok(Err(error)) => return Err(error),
            Err(_) => invalid(format!(
                "registry read deadline exceeded on attempt {attempt} of {MAX_ATTEMPTS}"
            )),
        };
        if attempt == MAX_ATTEMPTS || Instant::now() >= deadline {
            return Err(error);
        }
        // Jitter keeps simultaneous cold nodes from retrying in lockstep.
        let delay =
            Duration::from_millis((1000 << (attempt - 1)) + u64::from(rand::random::<u8>()));
        sleep_until((Instant::now() + delay).min(deadline)).await;
        if Instant::now() >= deadline {
            return Err(error);
        }
    }
}

/// How long a layer read may wait for its next bytes (or for the response
/// to start) before the attempt is abandoned and retried (#2424).
pub(crate) const LAYER_IDLE: Duration = Duration::from_secs(60);

/// The slowest average rate a whole layer pull may run at, across its
/// attempts: about half a megabit a second. With [`LAYER_TOTAL_FLOOR`] it
/// bounds a registry that trickles a byte a minute forever.
pub(crate) const LAYER_MIN_RATE: u64 = 64 * 1024;

/// The least time any layer pull gets, however small the layer.
pub(crate) const LAYER_TOTAL_FLOOR: Duration = Duration::from_secs(360);

/// Bytes gathered before each write to the upload file, so a large layer
/// costs one blocking write per megabyte rather than one per network read.
pub(crate) const LAYER_WRITE_BATCH: usize = 1 << 20;

/// Why a layer could not be pulled into the blob store.
#[derive(Debug, thiserror::Error)]
pub(crate) enum LayerPullError {
    /// The layer, or the image's layers together, can't fit under
    /// `[images] max_storage`. Refused before any byte is requested.
    #[error(
        "physical image storage quota exceeded: {what} needs {needed} bytes, \
         {remaining} bytes remain under [images] max_storage"
    )]
    NoRoom {
        what: String,
        needed: u64,
        remaining: u64,
    },
    /// The descriptor is unusable: a bad digest or a negative size.
    #[error("invalid layer descriptor for {digest}: {reason}")]
    Descriptor { digest: String, reason: String },
    /// The registry refused, or kept failing until the attempts ran out.
    #[error("registry read of {digest} failed: {reason}")]
    Registry { digest: String, reason: String },
    /// The bytes received are not the bytes the descriptor names.
    #[error("layer {digest} {reason}")]
    Integrity { digest: String, reason: String },
    /// Every attempt together took longer than the layer's size allows.
    #[error(
        "layer {digest} of {size} bytes did not arrive within {seconds} s \
         ({received} bytes received): the registry is slower than {rate} KiB/s"
    )]
    TooSlow {
        digest: String,
        size: u64,
        seconds: u64,
        received: u64,
        rate: u64,
    },
    /// The blob store refused a write or the publication.
    #[error(transparent)]
    Store(#[from] crate::pickle::types::PickleError),
}

/// Refuse `needed` bytes of new layers that the store's ceiling can't hold.
pub(crate) fn check_room(
    store: &crate::pickle::store::BlobStore,
    what: &str,
    needed: u64,
) -> Result<(), LayerPullError> {
    match store.remaining_capacity()? {
        Some(remaining) if needed > remaining => Err(LayerPullError::NoRoom {
            what: what.to_string(),
            needed,
            remaining,
        }),
        _ => Ok(()),
    }
}

/// Stream one layer from a registry into `store`: each attempt appends to
/// one upload file while hashing, so memory holds at most
/// [`LAYER_WRITE_BATCH`] bytes. The blob is published only after its digest
/// and size match `layer` (#2424).
///
/// An attempt fails when no bytes arrive for [`LAYER_IDLE`], not when the
/// layer takes long. A retry asks for the rest with an HTTP `Range` request;
/// a registry that answers with the whole blob instead starts over. Every
/// attempt together gets [`LAYER_TOTAL_FLOOR`] or the time the layer takes
/// at [`LAYER_MIN_RATE`], whichever is longer.
pub(crate) async fn pull_layer_to_store(
    client: &Client,
    reference: &Reference,
    layer: &oci_client::manifest::OciDescriptor,
    store: &crate::pickle::store::BlobStore,
) -> Result<(), LayerPullError> {
    let digest = crate::pickle::types::Digest::new(&layer.digest).map_err(|error| {
        LayerPullError::Descriptor {
            digest: layer.digest.clone(),
            reason: error.to_string(),
        }
    })?;
    let size = u64::try_from(layer.size).map_err(|_| LayerPullError::Descriptor {
        digest: layer.digest.clone(),
        reason: format!("negative size {}", layer.size),
    })?;
    check_room(store, &format!("layer {}", layer.digest), size)?;
    let mut transfer = LayerTransfer {
        client,
        reference,
        layer,
        store,
        size,
        upload: store.initiate_upload().await?,
        hasher: Sha256::new(),
        received: 0,
        resumed: false,
    };
    let result = transfer.run().await;
    match result {
        Ok(()) => Ok(store
            .commit_upload_as_blob(&transfer.upload, &digest)
            .await?),
        Err(error) => {
            if let Err(cancel) = store.cancel_upload(&transfer.upload).await {
                crate::diag!(
                    "warning: could not remove the partial download of {}: {cancel}",
                    layer.digest
                );
            }
            Err(error)
        }
    }
}

/// How one attempt of a layer transfer ended, when it didn't finish.
enum AttemptFailure {
    /// Worth another attempt: a stall, a broken connection, a throttle.
    Transient(String),
    /// Retrying would get the same answer.
    Terminal(LayerPullError),
}

/// One layer on its way into an upload file.
struct LayerTransfer<'a> {
    client: &'a Client,
    reference: &'a Reference,
    layer: &'a oci_client::manifest::OciDescriptor,
    store: &'a crate::pickle::store::BlobStore,
    size: u64,
    upload: String,
    hasher: Sha256,
    /// Bytes hashed and written to the upload so far.
    received: u64,
    /// Whether some of those bytes came from a ranged retry.
    resumed: bool,
}

impl LayerTransfer<'_> {
    /// Attempt the transfer until it completes, fails for good, runs out of
    /// attempts or passes the whole-layer deadline.
    async fn run(&mut self) -> Result<(), LayerPullError> {
        use tokio::time::{Instant, sleep_until, timeout_at};
        let total = LAYER_TOTAL_FLOOR.max(Duration::from_secs(self.size / LAYER_MIN_RATE));
        let deadline = Instant::now() + total;
        let mut attempt = 0;
        loop {
            attempt += 1;
            let reason = match timeout_at(deadline, self.attempt()).await {
                Ok(Ok(())) => return Ok(()),
                Ok(Err(AttemptFailure::Terminal(error))) => return Err(error),
                Ok(Err(AttemptFailure::Transient(reason))) => reason,
                Err(_) => return Err(self.too_slow(total)),
            };
            if attempt == MAX_ATTEMPTS {
                return Err(LayerPullError::Registry {
                    digest: self.layer.digest.clone(),
                    reason: format!("{reason} (attempt {attempt} of {MAX_ATTEMPTS})"),
                });
            }
            let delay =
                Duration::from_millis((1000 << (attempt - 1)) + u64::from(rand::random::<u8>()));
            sleep_until((Instant::now() + delay).min(deadline)).await;
            if Instant::now() >= deadline {
                return Err(self.too_slow(total));
            }
        }
    }

    fn too_slow(&self, total: Duration) -> LayerPullError {
        LayerPullError::TooSlow {
            digest: self.layer.digest.clone(),
            size: self.size,
            seconds: total.as_secs(),
            received: self.received,
            rate: LAYER_MIN_RATE / 1024,
        }
    }

    /// Drop what was received and start the upload again from byte 0.
    async fn restart(&mut self) -> Result<(), AttemptFailure> {
        let terminal = |error: crate::pickle::types::PickleError| {
            AttemptFailure::Terminal(LayerPullError::Store(error))
        };
        self.store
            .cancel_upload(&self.upload)
            .await
            .map_err(terminal)?;
        self.upload = self.store.initiate_upload().await.map_err(terminal)?;
        self.hasher = Sha256::new();
        self.received = 0;
        self.resumed = false;
        Ok(())
    }

    /// One request: the whole blob, or the rest of it after `received`.
    async fn attempt(&mut self) -> Result<(), AttemptFailure> {
        use futures_util::StreamExt;
        use oci_client::client::BlobResponse;
        let request = async {
            if self.received == 0 {
                self.client
                    .pull_blob_stream(self.reference, self.layer)
                    .await
                    .map(|stream| (stream, false))
            } else {
                self.client
                    .pull_blob_stream_partial(self.reference, self.layer, self.received, None)
                    .await
                    .map(|response| match response {
                        BlobResponse::Full(stream) => (stream, false),
                        BlobResponse::Partial(stream) => (stream, true),
                    })
            }
        };
        let (mut stream, partial) = match tokio::time::timeout(LAYER_IDLE, request).await {
            Err(_) => {
                return Err(AttemptFailure::Transient(format!(
                    "no response within {} s",
                    LAYER_IDLE.as_secs()
                )));
            }
            Ok(Err(error)) if is_transient(&error) => {
                return Err(AttemptFailure::Transient(error.to_string()));
            }
            Ok(Err(error)) => {
                return Err(AttemptFailure::Terminal(LayerPullError::Registry {
                    digest: self.layer.digest.clone(),
                    reason: error.to_string(),
                }));
            }
            Ok(Ok(response)) => response,
        };
        if self.received > 0 {
            if partial {
                self.resumed = true;
            } else {
                // The registry ignored the range and sent the whole blob.
                self.restart().await?;
            }
        }

        let mut batch = Vec::with_capacity(LAYER_WRITE_BATCH.min(self.size as usize));
        let ended = loop {
            let next = match tokio::time::timeout(LAYER_IDLE, stream.next()).await {
                Err(_) => Err(format!("no bytes for {} s", LAYER_IDLE.as_secs())),
                Ok(None) => break Ok(()),
                // oci-client checks the digest of a whole response as it
                // ends; the hash below decides, so its verdict is the end.
                Ok(Some(Err(error))) if is_digest_verdict(&error) => break Ok(()),
                Ok(Some(Err(error))) => Err(format!("response broke off: {error}")),
                Ok(Some(Ok(bytes))) => Ok(bytes),
            };
            let bytes = match next {
                Ok(bytes) => bytes,
                Err(reason) => break Err(reason),
            };
            let arrived = self.received + batch.len() as u64 + bytes.len() as u64;
            if arrived > self.size {
                return Err(self.integrity(format!(
                    "is larger than its descriptor's {} bytes",
                    self.size
                )));
            }
            batch.extend_from_slice(&bytes);
            if batch.len() >= LAYER_WRITE_BATCH {
                self.write(&mut batch).await?;
            }
        };
        // Keep what did arrive: a retry asks only for the rest.
        self.write(&mut batch).await?;
        if let Err(reason) = ended {
            return Err(AttemptFailure::Transient(reason));
        }
        if self.received != self.size {
            return Err(self.integrity(format!(
                "size mismatch: expected {}, received {}",
                self.size, self.received
            )));
        }
        let actual = format!("sha256:{}", hex::encode(self.hasher.clone().finalize()));
        if actual != self.layer.digest {
            if self.resumed {
                // A registry may honour a range on bytes it then changed;
                // a mismatch after a resume earns one clean retry.
                self.restart().await?;
                return Err(AttemptFailure::Transient(format!(
                    "a resumed transfer hashed to {actual}"
                )));
            }
            return Err(self.integrity(format!(
                "digest mismatch: expected {}, received {actual}",
                self.layer.digest
            )));
        }
        Ok(())
    }

    /// Hash and append `batch` to the upload, leaving it empty.
    async fn write(&mut self, batch: &mut Vec<u8>) -> Result<(), AttemptFailure> {
        if batch.is_empty() {
            return Ok(());
        }
        self.hasher.update(&batch[..]);
        self.store
            .write_upload_chunk(&self.upload, batch)
            .await
            .map_err(|error| AttemptFailure::Terminal(LayerPullError::Store(error)))?;
        self.received += batch.len() as u64;
        batch.clear();
        Ok(())
    }

    fn integrity(&self, reason: String) -> AttemptFailure {
        AttemptFailure::Terminal(LayerPullError::Integrity {
            digest: self.layer.digest.clone(),
            reason,
        })
    }
}

/// Whether a stream error is oci-client's digest check of a whole response.
fn is_digest_verdict(error: &std::io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|inner| inner.is::<oci_client::errors::DigestError>())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};
    use tokio::time::Instant;

    #[test]
    fn verify_accepts_content_whose_digest_is_the_known_answer() {
        let expected = concat!(
            "sha256:",
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert!(verify(b"abc", expected, Some(3)).is_ok());
        assert!(verify(b"abd", expected, Some(3)).is_err());
    }

    const BUDGET: RegistryReadBudget = RegistryReadBudget {
        attempt: Duration::from_secs(10),
        total: Duration::from_secs(60),
    };

    fn server_error(code: u16) -> OciDistributionError {
        OciDistributionError::ServerError {
            code,
            url: "https://registry.example/v2/".into(),
            message: "injected".into(),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_stalled_attempt_is_abandoned_and_retried() {
        let attempts = AtomicU32::new(0);
        let started = Instant::now();
        let value = retry_registry_read(BUDGET, || {
            let attempt = attempts.fetch_add(1, Ordering::SeqCst);
            async move {
                if attempt == 0 {
                    std::future::pending::<()>().await;
                }
                Ok(attempt)
            }
        })
        .await
        .unwrap();
        assert_eq!(value, 1);
        let elapsed = started.elapsed();
        assert!(
            elapsed >= BUDGET.attempt,
            "retried before the attempt ceiling"
        );
        assert!(
            elapsed < BUDGET.attempt + Duration::from_secs(2),
            "{elapsed:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn persistent_stalls_end_within_the_total_budget() {
        let attempts = AtomicU32::new(0);
        let started = Instant::now();
        let error = retry_registry_read(BUDGET, || {
            attempts.fetch_add(1, Ordering::SeqCst);
            std::future::pending::<oci_client::errors::Result<()>>()
        })
        .await
        .unwrap_err();
        assert!(error.to_string().contains("deadline exceeded"), "{error}");
        assert_eq!(attempts.load(Ordering::SeqCst), MAX_ATTEMPTS);
        assert!(started.elapsed() <= BUDGET.total);
    }

    #[tokio::test(start_paused = true)]
    async fn the_total_budget_truncates_a_long_attempt_ceiling() {
        let budget = RegistryReadBudget {
            attempt: Duration::from_secs(50),
            total: Duration::from_secs(60),
        };
        let attempts = AtomicU32::new(0);
        let started = Instant::now();
        retry_registry_read(budget, || {
            attempts.fetch_add(1, Ordering::SeqCst);
            std::future::pending::<oci_client::errors::Result<()>>()
        })
        .await
        .unwrap_err();
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
        assert_eq!(started.elapsed(), budget.total);
    }

    #[tokio::test(start_paused = true)]
    async fn server_and_gateway_errors_are_retried_with_backoff() {
        for code in [408, 429, 500, 502, 503, 504] {
            let attempts = AtomicU32::new(0);
            let started = Instant::now();
            let value = retry_registry_read(BUDGET, || {
                let attempt = attempts.fetch_add(1, Ordering::SeqCst);
                async move {
                    if attempt < 2 {
                        return Err(server_error(code));
                    }
                    Ok(attempt)
                }
            })
            .await
            .unwrap();
            assert_eq!(value, 2, "HTTP {code}");
            // One second, then two, each with under 256 ms of jitter.
            assert!(started.elapsed() >= Duration::from_secs(3), "HTTP {code}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn terminal_errors_are_not_retried() {
        for error in [
            server_error(401),
            server_error(403),
            server_error(404),
            invalid("upstream content digest mismatch"),
        ] {
            let message = error.to_string();
            let mut error = Some(error);
            let attempts = AtomicU32::new(0);
            let result: oci_client::errors::Result<()> = retry_registry_read(BUDGET, || {
                attempts.fetch_add(1, Ordering::SeqCst);
                let error = error.take();
                async move { Err(error.unwrap_or_else(|| invalid("called twice"))) }
            })
            .await;
            assert_eq!(result.unwrap_err().to_string(), message);
            assert_eq!(attempts.load(Ordering::SeqCst), 1, "{message}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn persistent_transient_errors_stop_after_four_attempts() {
        let attempts = AtomicU32::new(0);
        let result: oci_client::errors::Result<()> = retry_registry_read(BUDGET, || {
            attempts.fetch_add(1, Ordering::SeqCst);
            async { Err(server_error(503)) }
        })
        .await;
        assert!(result.unwrap_err().to_string().contains("503"));
        assert_eq!(attempts.load(Ordering::SeqCst), MAX_ATTEMPTS);
    }

    #[test]
    fn every_read_class_leaves_room_to_retry_a_stalled_attempt() {
        for budget in [METADATA_READ, BUFFERED_BLOB_READ] {
            assert!(budget.total >= budget.attempt * 2 + Duration::from_secs(2));
        }
    }

    /// A `localhost` registry certificate signed by a private CA, as rustls
    /// server material offering both HTTP/2 and HTTP/1.1.
    fn private_ca_server_config() -> rustls::ServerConfig {
        let hierarchy = crate::sesame::ca::generate_ca_hierarchy("registry-ca", b"ikm").unwrap();
        let (leaf_der, key_der, _) = crate::sesame::ca::issue_end_entity_cert(
            "localhost",
            crate::sesame::types::SerialNumber(7),
            Duration::from_secs(3600),
            &["localhost".to_string()],
            &[rcgen::ExtendedKeyUsagePurpose::ServerAuth],
            &hierarchy.node.signing_keypair,
            &hierarchy.node.certificate_params,
        )
        .unwrap();
        let mut config = rustls::ServerConfig::builder_with_provider(std::sync::Arc::new(
            crate::tls_provider::ring(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![rustls::pki_types::CertificateDer::from(leaf_der)],
            rustls::pki_types::PrivateKeyDer::try_from(key_der).unwrap(),
        )
        .unwrap();
        config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
        config
    }

    /// Accept TLS connections on `localhost`, record the ALPN protocols the
    /// client first offered, then try to finish each handshake with a private-CA cert.
    async fn spawn_private_ca_registry() -> (u16, tokio::sync::oneshot::Receiver<Vec<Vec<u8>>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (offered_tx, offered_rx) = tokio::sync::oneshot::channel();
        let config = std::sync::Arc::new(private_ca_server_config());
        tokio::spawn(async move {
            // oci-client may probe `/v2/` before the manifest request, so
            // keep accepting; the first handshake answers the ALPN question.
            let mut offered_tx = Some(offered_tx);
            while let Ok((tcp, _)) = listener.accept().await {
                let acceptor =
                    tokio_rustls::LazyConfigAcceptor::new(rustls::server::Acceptor::default(), tcp);
                let Ok(start) = acceptor.await else {
                    continue;
                };
                let offered = start
                    .client_hello()
                    .alpn()
                    .map(|protocols| protocols.map(<[u8]>::to_vec).collect())
                    .unwrap_or_default();
                if let Some(tx) = offered_tx.take() {
                    let _ = tx.send(offered);
                }
                let _ = start.into_stream(config.clone()).await;
            }
        });
        (port, offered_rx)
    }

    async fn pull_from_localhost(port: u16) -> Result<(), OciDistributionError> {
        let client = registry_client(ClientProtocol::Https).unwrap();
        let reference = Reference::with_tag(
            format!("localhost:{port}"),
            "library/alpine".into(),
            "latest".into(),
        );
        client
            .pull_manifest_raw(&reference, &RegistryAuth::Anonymous, MEDIA_TYPES)
            .await
            .map(|_| ())
    }

    /// reqwest 0.13 checks public certificates against the host's trust
    /// store by default, and refuses to build a client on a host without a CA
    /// bundle. Registry pulls keep the Mozilla roots the binary ships, as
    /// reqwest 0.12 did, and nothing else.
    #[test]
    fn registry_client_trusts_only_the_bundled_mozilla_roots() {
        for protocol in [
            ClientProtocol::Https,
            ClientProtocol::Http,
            ClientProtocol::HttpsExcept(vec!["127.0.0.1:5000".into()]),
        ] {
            let config = registry_client_config(protocol);
            assert_eq!(
                config.tls_certs_only.len(),
                webpki_root_certs::TLS_SERVER_ROOT_CERTS.len()
            );
            assert!(config.extra_root_certificates.is_empty());
            assert!(!config.accept_invalid_certificates);
        }
    }

    /// oci-client's `Client::new` quietly falls back to a bare reqwest client,
    /// with reqwest's own trust and crypto defaults, when the config fails to
    /// build. Ours must build exactly as configured.
    #[test]
    fn registry_client_builds_from_its_config_without_falling_back() {
        for protocol in [ClientProtocol::Https, ClientProtocol::Http] {
            Client::try_from(registry_client_config(protocol)).unwrap();
        }
    }

    /// reqwest's fallback provider is aws-lc; registry TLS uses ring, like
    /// every other rustls config in the binary.
    #[test]
    fn building_a_registry_client_uses_ring() {
        registry_client(ClientProtocol::Https).unwrap();

        let installed = rustls::crypto::CryptoProvider::get_default()
            .expect("a process crypto provider is installed");
        let suites = |provider: &rustls::crypto::CryptoProvider| {
            provider
                .cipher_suites
                .iter()
                .map(|suite| suite.suite())
                .collect::<Vec<_>>()
        };
        assert_eq!(suites(installed), suites(&crate::tls_provider::ring()));
    }

    #[tokio::test]
    async fn registry_client_refuses_a_registry_signed_by_a_private_ca() {
        let (port, _) = spawn_private_ca_registry().await;

        let error = pull_from_localhost(port).await.unwrap_err();

        assert!(
            format!("{error:?}").contains("UnknownIssuer"),
            "expected an untrusted-issuer refusal, got {error:?}"
        );
    }

    /// oci-client has no `http1_only` knob, and `object_store` turns on
    /// reqwest's `http2` feature for the whole build, so registry pulls offer
    /// HTTP/2 where reqwest 0.12 offered HTTP/1.1 only. This pins that known
    /// difference: if it changes, revisit the registry passage in chapter 1.
    #[tokio::test]
    async fn registry_client_offers_http2_alongside_http1() {
        let (port, offered) = spawn_private_ca_registry().await;

        let _ = pull_from_localhost(port).await;

        assert_eq!(
            offered.await.unwrap(),
            [b"h2".to_vec(), b"http/1.1".to_vec()]
        );
    }
}
