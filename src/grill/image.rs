/// OCI image pulling and unpacking.
///
/// Pulls container images from OCI-compliant registries (Docker Hub,
/// GHCR, etc.) using the OCI Distribution API. Layers are cached as
/// content-addressed blobs and unpacked into a rootfs directory that
/// runc can use directly.
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use sha2::{Digest, Sha256};

use std::collections::BTreeMap;

use oci_client::errors::OciDistributionError;
use oci_client::manifest::OciDescriptor;

use super::oci_pull::retry_registry_read;
use super::whiteout::{self, LayerEntries, LayerEntry};

mod gc;
pub use gc::{CollectionProblem, ImageStoreStatus, RootfsGcReport, UnpackedSizes};

/// A parsed OCI image reference.
///
/// Normalises Docker Hub shorthand: `"alpine"` becomes
/// `docker.io/library/alpine:latest`.
#[derive(Debug, Clone, PartialEq)]
pub struct ImageReference {
    pub registry: String,
    pub repository: String,
    /// What a pull asks for: the tag, or the digest when there is one.
    pub tag: String,
    /// The tag a reference bound at apply still carries for people
    /// (`nginx:1.27@sha256:…` keeps `1.27`). The pull ignores it; the
    /// pull-through cache records the image under it, so a later apply can
    /// bind the tag from the cache while upstream is down.
    pub bound_tag: Option<String>,
}

/// Errors from image operations.
#[derive(Debug, thiserror::Error)]
pub enum ImageError {
    #[error("invalid image reference: {0}")]
    InvalidReference(String),

    #[error("failed to pull manifest for {image}: {reason}")]
    ManifestPull { image: String, reason: String },

    #[error("failed to pull layer {digest}: {reason}")]
    LayerPull { digest: String, reason: String },

    #[error("digest mismatch for layer {digest}: expected {expected}, got {actual}")]
    DigestMismatch {
        digest: String,
        expected: String,
        actual: String,
    },

    #[error("failed to unpack layer {digest}: {reason}")]
    UnpackFailed { digest: String, reason: String },

    #[error("invalid image config {digest}: {reason}")]
    InvalidConfig { digest: String, reason: String },

    #[error(transparent)]
    NoBuild(NoBuildForNode),

    #[error("io error: {0}")]
    Io(std::io::Error),
}

/// An image with nothing for this node's architecture (#3376).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoBuildForNode {
    /// The image, as the workload names it.
    pub image: String,
    /// What this node runs, such as `linux/arm64`.
    pub platform: String,
    /// What the image is built for, as far as that is known.
    pub offered: Vec<String>,
}

impl std::fmt::Display for NoBuildForNode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            image,
            platform,
            offered,
        } = self;
        write!(
            f,
            "image {image} has no build for {platform}, which this node runs"
        )?;
        if !offered.is_empty() {
            write!(f, " (it has {})", offered.join(", "))?;
        }
        write!(
            f,
            ": build it for {platform} too (`platform` in its [build.*] section, or \
             `docker buildx build --platform`), or keep the app on other nodes with \
             `placement.required`"
        )
    }
}

impl std::error::Error for NoBuildForNode {}

/// The platforms an image says it has, for a message. The image's author
/// wrote these names, so one that isn't a short plain word is `unknown`, and
/// only the first few are kept.
pub(crate) fn offered_platforms<'a>(
    platforms: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> Vec<String> {
    const MAX_NAMED: usize = 8;
    let plain = |word: &str| {
        (1..=16).contains(&word.len()) && word.bytes().all(|byte| byte.is_ascii_alphanumeric())
    };
    let mut names = Vec::new();
    for (os, architecture) in platforms {
        let name = if plain(os) && plain(architecture) {
            format!("{os}/{architecture}")
        } else {
            "unknown".to_string()
        };
        if names.len() < MAX_NAMED && !names.contains(&name) {
            names.push(name);
        }
    }
    names
}

crate::error_chain::cause_from!(ImageError::Io(std::io::Error),);

impl ImageReference {
    /// Parse an image reference string into its components.
    ///
    /// Handles Docker Hub shorthand:
    /// - `"alpine"` → `docker.io/library/alpine:latest`
    /// - `"alpine:3.19"` → `docker.io/library/alpine:3.19`
    /// - `"myuser/myimage:v1"` → `docker.io/myuser/myimage:v1`
    /// - `"ghcr.io/org/image:sha"` → as-is
    /// - `"localhost:5000/myimage:v1"` → as-is
    pub fn parse(s: &str) -> Result<Self, ImageError> {
        let s = s.trim();
        if s.is_empty() {
            return Err(ImageError::InvalidReference(
                "empty image reference".to_string(),
            ));
        }

        // Split off the tag (last `:` that isn't part of a port number)
        let (name_part, tag, bound_tag) = split_name_tag(s);

        // Determine if the first component is a registry (contains `.` or `:`)
        let parts: Vec<&str> = name_part.splitn(2, '/').collect();

        let (registry, repository) = if parts.len() == 1 {
            // Bare name like "alpine" → docker.io/library/alpine
            ("docker.io".to_string(), format!("library/{}", parts[0]))
        } else {
            let first = parts[0];
            if first.contains('.') || first.contains(':') {
                // Custom registry like "ghcr.io/org/image" or "localhost:5000/image"
                (first.to_string(), parts[1].to_string())
            } else {
                // Docker Hub user repo like "myuser/myimage"
                ("docker.io".to_string(), name_part.to_string())
            }
        };

        Ok(Self {
            registry,
            repository,
            tag,
            bound_tag,
        })
    }

    /// Format as a full reference string. A digest in the tag position
    /// formats as `registry/repository@sha256:…`, which the OCI client
    /// parses as a digest reference.
    pub fn full_reference(&self) -> String {
        if self.tag.starts_with("sha256:") {
            format!("{}/{}@{}", self.registry, self.repository, self.tag)
        } else {
            format!("{}/{}:{}", self.registry, self.repository, self.tag)
        }
    }

    /// Convert to an `oci_client::Reference` for the client.
    pub fn to_oci_reference(&self) -> Result<oci_client::Reference, ImageError> {
        self.full_reference()
            .parse()
            .map_err(|e: oci_client::ParseError| {
                ImageError::InvalidReference(format!("{}: {e}", self.full_reference()))
            })
    }
}

/// Split an image name into (name, tag, bound tag). Defaults tag to
/// "latest".
///
/// A digest-pinned reference (`name@sha256:…`) carries the digest in
/// the tag position — content addressing makes a tag redundant, and
/// downstream code recognises the `sha256:` prefix.
fn split_name_tag(s: &str) -> (&str, String, Option<String>) {
    // A digest wins over a tag. A reference bound at apply carries both
    // (`nginx:1.27@sha256:…`): the tag is for people, so it's kept aside.
    if let Some((name, digest)) = s.split_once('@') {
        let (name, tag) = split_tag(name);
        return (name, digest.to_string(), tag.map(str::to_string));
    }
    match split_tag(s) {
        (name, Some(tag)) => (name, tag.to_string(), None),
        (name, None) => (name, "latest".to_string(), None),
    }
}

/// Split `name:tag` at the tag's `:`. Only a `:` after the last `/` starts a
/// tag; one before it is a registry port (`localhost:5000/app`).
fn split_tag(s: &str) -> (&str, Option<&str>) {
    let after_last_slash = s.rfind('/').map(|i| i + 1).unwrap_or(0);
    match s[after_last_slash..].rfind(':') {
        Some(colon) => {
            let at = after_last_slash + colon;
            (&s[..at], Some(&s[at + 1..]))
        }
        None => (s, None),
    }
}

/// Whether plain HTTP may reach `registry`. Remote registries stay on HTTPS;
/// local development registries and test fixtures on the same host don't need
/// a certificate merely to move bytes that are verified by digest anyway.
pub(crate) fn is_loopback_registry(registry: &str) -> bool {
    registry.starts_with("127.0.0.1:") || registry.starts_with("localhost:")
}

/// Registries that serve digest-pinned images on behalf of an upstream host,
/// e.g. `public.ecr.aws` → `mirror.internal:5000`.
///
/// A digest names exact bytes and every pull verifies the whole digest chain,
/// so a mirror can make a pull faster or fail it, but can never substitute
/// content. Tag references always go to their own registry: a mirror could
/// answer a mutable tag with a different image.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(
    try_from = "BTreeMap<String, String>",
    into = "BTreeMap<String, String>"
)]
pub struct ImageMirrors(BTreeMap<String, String>);

impl TryFrom<BTreeMap<String, String>> for ImageMirrors {
    type Error = ImageError;

    fn try_from(mirrors: BTreeMap<String, String>) -> Result<Self, Self::Error> {
        Self::new(mirrors)
    }
}

impl From<ImageMirrors> for BTreeMap<String, String> {
    fn from(mirrors: ImageMirrors) -> Self {
        mirrors.0
    }
}

impl ImageMirrors {
    /// Validate `upstream host → mirror host[:port]` pairs.
    pub fn new(mirrors: BTreeMap<String, String>) -> Result<Self, ImageError> {
        for (upstream, mirror) in &mirrors {
            for host in [upstream, mirror] {
                let valid = !host.is_empty()
                    && !host.contains(['/', '@', '?', '#'])
                    && !host.chars().any(char::is_whitespace);
                if !valid {
                    return Err(ImageError::InvalidReference(format!(
                        "image mirror {upstream:?} = {mirror:?} must map one registry \
                         host[:port] to another, without a scheme or path"
                    )));
                }
            }
        }
        Ok(Self(mirrors))
    }

    /// The same repository and digest on `image`'s mirror, if it has one
    /// and `image` is pinned by digest.
    pub fn mirror_for(&self, image: &ImageReference) -> Option<ImageReference> {
        if !image.tag.starts_with("sha256:") {
            return None;
        }
        let mirror = self.0.get(&image.registry)?;
        Some(ImageReference {
            registry: mirror.clone(),
            repository: image.repository.clone(),
            tag: image.tag.clone(),
            bound_tag: image.bound_tag.clone(),
        })
    }

    /// Mirrors reached over plain HTTP (see [`is_loopback_registry`]).
    pub(crate) fn loopback_hosts(&self) -> Vec<String> {
        self.0
            .values()
            .filter(|mirror| is_loopback_registry(mirror))
            .cloned()
            .collect()
    }

    /// The configured `upstream → mirror` pairs.
    pub fn as_map(&self) -> &BTreeMap<String, String> {
        &self.0
    }
}

/// An image's blobs, materialised in local storage.
#[derive(Debug, Clone)]
pub struct LocalImageBlobs {
    /// Layer blobs, in manifest order (base first).
    pub layers: Vec<PathBuf>,
    /// The config blob.
    pub config: PathBuf,
    /// The config blob's digest, as the manifest names it.
    pub config_digest: String,
    /// The platform manifest that names the config and layers.
    pub manifest: Option<LocalMetadataBlob>,
    /// The image index that named the platform manifest, when the image was
    /// asked for by its index.
    pub index: Option<LocalMetadataBlob>,
}

/// A manifest or index blob held locally: its digest and where its bytes
/// are. Kept as pin metadata after an unpack, so a warm digest pin starts
/// without asking the source again (#2421).
#[derive(Debug, Clone)]
pub struct LocalMetadataBlob {
    /// The digest that names the bytes, `sha256:…`.
    pub digest: String,
    /// The blob's path in local storage.
    pub path: PathBuf,
}

/// An unpacked image: its root filesystem and the config that says how
/// to run it.
#[derive(Debug, Clone)]
pub struct PulledImage {
    /// The shared, read-only rootfs generation.
    pub rootfs: PathBuf,
    /// The image's `Entrypoint`, `Cmd`, `Env`, `WorkingDir`, `User` and
    /// `StopSignal`, parsed from the digest-verified config blob.
    pub config: super::image_config::ImageConfig,
}

/// A cluster-backed layer source consulted before any external
/// registry (Phase 12 C2). Implemented over the Pickle catalog +
/// P2P pulls; injected late because the cluster subsystems start
/// after the runtime is selected.
///
/// `fetch_cluster_image` returns:
/// - `Ok(Some(blobs))` — the catalog knows `repository:tag`; its
///   config and layer blobs are now local and digest-verified.
/// - `Ok(None)` — not a cluster image; fall through to the external
///   registry.
/// - `Err(_)` — the catalog knows the image but it has no build for this
///   node, or its layers could not be materialised.
///   The caller must NOT fall back: the same name
///   on an external registry is a different (wrong) image.
pub trait ClusterImageSource: Send + Sync {
    fn fetch_cluster_image<'a>(
        &'a self,
        repository: &'a str,
        tag: &'a str,
    ) -> ClusterFetchFuture<'a>;

    /// Pull-through cache for external references, consulted after the
    /// cluster candidates miss. `Ok(None)` = cache disabled or
    /// unavailable — fall through to a direct external pull. Unlike
    /// `fetch_cluster_image`, an error here is also a fall-through
    /// (same image identity upstream, so a direct pull is safe).
    fn fetch_pull_through<'a>(&'a self, image: &'a ImageReference) -> ClusterFetchFuture<'a> {
        let _ = image;
        Box::pin(std::future::ready(Ok(None)))
    }
}

/// Boxed future returned by [`ClusterImageSource::fetch_cluster_image`]
/// (the trait must be `dyn`-safe, so no `impl Future` here).
pub type ClusterFetchFuture<'a> = std::pin::Pin<
    Box<
        dyn std::future::Future<Output = Result<Option<LocalImageBlobs>, ClusterFetchError>>
            + Send
            + 'a,
    >,
>;

/// Why a cluster source couldn't hand over an image it knows.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ClusterFetchError {
    /// The image is an index with nothing for this node.
    #[error("no build for {platform}")]
    NoBuild {
        /// What this node runs, such as `linux/arm64`.
        platform: String,
        /// The platforms the index names.
        offered: Vec<String>,
    },
    /// Its blobs couldn't be fetched, or the catalogue couldn't be read.
    #[error("{0}")]
    Failed(String),
}

impl From<&str> for ClusterFetchError {
    fn from(reason: &str) -> Self {
        Self::Failed(reason.to_string())
    }
}

/// Most bytes of file content one unpack may write, across all of an
/// image's layers (#2385). A gzip of zeros expands about a thousandfold,
/// so a layer's compressed size says nothing about this.
pub const MAX_UNPACKED_BYTES: u64 = 16 << 30;

/// Most tar entries one unpack may read, across all of an image's layers,
/// whiteouts and skipped device nodes included.
pub const MAX_UNPACKED_ENTRIES: u64 = 1_000_000;

/// Free space an unpack always leaves on the image filesystem, so a large
/// image can't take the room logs, metrics and the Raft log need.
pub const UNPACK_FREE_RESERVE_BYTES: u64 = 1 << 30;

/// Ceilings on what one unpack may write (#2385).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnpackLimits {
    /// Bytes of file content, counted from each entry's header before it is
    /// written (a sparse file counts its full size).
    pub max_bytes: u64,
    /// Tar entries read.
    pub max_entries: u64,
}

impl Default for UnpackLimits {
    fn default() -> Self {
        Self {
            max_bytes: MAX_UNPACKED_BYTES,
            max_entries: MAX_UNPACKED_ENTRIES,
        }
    }
}

/// The per-generation publication locks of an [`ImageStore`].
type GenerationLocks = tokio::sync::Mutex<HashMap<PathBuf, std::sync::Arc<tokio::sync::Mutex<()>>>>;

/// What an [`ImageStore`]'s clones share about unpacking.
#[derive(Default)]
struct UnpackState {
    /// Ceilings on each unpack, before the free-space reserve lowers them.
    limits: UnpackLimits,
    /// One lock per generation directory being published or collected
    /// (#2456). Re-unpacking a generation clears its directory, which can
    /// destroy a running container's rootfs; the lock and a marker check
    /// under it make a second pull reuse the published tree instead.
    /// Different images never wait for each other. An entry lives while
    /// someone holds its lock and is dropped afterwards.
    generation_locks: GenerationLocks,
    /// When each generation was last handed to a caller. A caller names
    /// the generation in its bundle only after `pull_and_unpack` returns, so
    /// until then this record is what keeps the collector off it (#2423).
    handed_out: tokio::sync::Mutex<HashMap<PathBuf, std::time::Instant>>,
    /// When the last collection pass started. Held for the whole pass, so
    /// at most one runs at a time.
    last_collection: std::sync::Arc<tokio::sync::Mutex<Option<std::time::Instant>>>,
    /// What `relish images` and `relish wtf` read about this store (#2524).
    status: ImageStoreStatus,
}

/// Content-addressed image store on disk.
///
/// Disk layout:
/// ```text
/// {store_root}/
///   blobs/sha256/{digest}/data               — raw layer blobs
///   rootfs/{registry}/{repo}/{tag}/          — unpacked filesystem
///   manifests/{registry}/{repo}/{tag}.json   — cached manifests
///   metadata/sha256/{digest}                 — verified raw indexes,
///                                              manifests and configs
/// ```
#[derive(Clone)]
pub struct ImageStore {
    store_root: PathBuf,
    blob_store:
        std::sync::Arc<std::sync::OnceLock<std::sync::Arc<crate::pickle::store::BlobStore>>>,
    /// Set once at startup when clustering is enabled; shared across
    /// clones (the runc grill holds one). A lock-free `OnceLock` read
    /// sits on every pull, a set happens at most once.
    cluster_source: std::sync::Arc<std::sync::OnceLock<std::sync::Arc<dyn ClusterImageSource>>>,
    /// Unpack limits and the locks and records shared by every clone's
    /// unpacks and collections. One `Arc` for all of them keeps the store
    /// small: the runtime enums that hold it are moved around by value.
    unpacking: std::sync::Arc<UnpackState>,
    /// Added to every file's uid and gid at unpack time, so a user
    /// namespace mapping container id 0 to this host id sees the image's
    /// own ownership (see `grill::userns`). `None` keeps the unpacking
    /// user as owner.
    owner_shift: Option<u32>,
    /// Registries tried before the origin for digest-pinned images.
    mirrors: ImageMirrors,
}

/// The path of a blob in the storage shared by the registry and the runtime.
pub(crate) fn cached_blob_path(root: &Path, digest: &str) -> PathBuf {
    root.join("blobs").join("sha256").join(digest).join("data")
}

impl ImageStore {
    /// Create a new image store at the given root directory.
    pub fn new(store_root: PathBuf) -> Self {
        Self {
            unpacking: std::sync::Arc::new(UnpackState {
                status: ImageStoreStatus::new(store_root.clone()),
                ..UnpackState::default()
            }),
            store_root,
            blob_store: std::sync::Arc::new(std::sync::OnceLock::new()),
            cluster_source: std::sync::Arc::new(std::sync::OnceLock::new()),
            owner_shift: None,
            mirrors: ImageMirrors::default(),
        }
    }

    /// Install the registry's shared physical payload budget before any pulls.
    pub fn set_blob_store(
        &self,
        store: std::sync::Arc<crate::pickle::store::BlobStore>,
    ) -> Result<(), String> {
        if store.base_dir() != self.store_root.as_path() {
            return Err("runtime and registry image directories differ".into());
        }
        self.blob_store
            .set(store)
            .map_err(|_| "runtime blob store already configured".into())
    }

    /// Unpack with `limits` instead of the defaults.
    pub fn with_unpack_limits(mut self, limits: UnpackLimits) -> Self {
        self.unpacking = std::sync::Arc::new(UnpackState {
            limits,
            status: self.unpacking.status.clone(),
            ..UnpackState::default()
        });
        self
    }

    /// The limits for the next unpack: the store's own, with the byte ceiling
    /// lowered to the image filesystem's free space less
    /// [`UNPACK_FREE_RESERVE_BYTES`]. A filesystem that can't be measured
    /// leaves the store's limits as they are.
    async fn unpack_limits_now(&self) -> UnpackLimits {
        let mut limits = self.unpacking.limits;
        if let Ok(usage) =
            crate::bun::disk_pressure::FilesystemUsage::measure(&self.store_root).await
        {
            let room = usage
                .available_bytes
                .saturating_sub(UNPACK_FREE_RESERVE_BYTES);
            limits.max_bytes = limits.max_bytes.min(room);
        }
        limits
    }

    /// Try `mirrors` before an image's own registry for digest-pinned pulls.
    pub fn with_mirrors(mut self, mirrors: ImageMirrors) -> Self {
        self.mirrors = mirrors;
        self
    }

    /// Unpack images with each file owned by `base` plus its uid and gid
    /// in the layer, for containers in a user namespace mapping container
    /// id 0 to host id `base`. Needs root.
    pub fn with_owner_shift(mut self, base: u32) -> Self {
        self.owner_shift = Some(base);
        self
    }

    /// Directory containing this runtime's selected image storage.
    #[cfg(target_os = "linux")]
    pub(crate) fn storage_directory(&self) -> &Path {
        &self.store_root
    }

    /// Install the cluster image source. Called once after the cluster
    /// subsystems start; later calls are ignored (`OnceLock`).
    pub fn set_cluster_source(&self, source: std::sync::Arc<dyn ClusterImageSource>) {
        let _ = self.cluster_source.set(source);
    }

    /// Unpack pre-fetched layer blobs into an immutable, content-addressed
    /// rootfs *generation* (REG5).
    ///
    /// The generation directory is named by a hash of the ordered layer
    /// digests, so two different images (or two tags of the same repo that
    /// point at different content) never share a rootfs. A tag move
    /// therefore extracts into a *fresh* directory and cannot delete or
    /// re-extract another generation while a container is running out of it
    /// — the container keeps the path it was started with. The same content is
    /// published once and then reused; clearing and rebuilding an already-live
    /// generation would briefly remove files from running containers.
    ///
    /// Tar extraction is CPU-bound, so it runs on a blocking task.
    async fn unpack_to(
        &self,
        layer_paths: Vec<PathBuf>,
        rootfs: PathBuf,
    ) -> Result<PathBuf, ImageError> {
        let generation = self.rootfs_generation_path(&rootfs, &layer_paths);
        // A published generation needs no lock: its marker is written only
        // after the tree is flushed, and atomically, so reading it is safe
        // while any other image unpacks (#2456).
        if self.claim_published(&generation).await {
            return Ok(generation);
        }
        let lock = self.generation_lock(&generation).await;
        let published = {
            let _guard = lock.lock().await;
            self.publish_generation(layer_paths, &generation).await
        };
        drop(lock);
        self.release_generation_locks().await;
        published.map(|()| generation)
    }

    /// The publication lock of `generation`, made on first use.
    async fn generation_lock(&self, generation: &Path) -> std::sync::Arc<tokio::sync::Mutex<()>> {
        self.unpacking
            .generation_locks
            .lock()
            .await
            .entry(generation.to_path_buf())
            .or_default()
            .clone()
    }

    /// Forget the locks nobody holds or waits for: the map's own reference
    /// is then the only one.
    async fn release_generation_locks(&self) {
        self.unpacking
            .generation_locks
            .lock()
            .await
            .retain(|_, lock| std::sync::Arc::strong_count(lock) > 1);
    }

    /// Unpack `layer_paths` into `generation` and publish it, unless another
    /// pull published it while this one waited. The caller holds the
    /// generation's lock.
    async fn publish_generation(
        &self,
        layer_paths: Vec<PathBuf>,
        generation: &Path,
    ) -> Result<(), ImageError> {
        if self.claim_published(generation).await {
            return Ok(());
        }
        let target = generation.to_path_buf();
        let complete = generation.with_extension("complete");
        let owner_shift = self.owner_shift;
        let limits = self.unpack_limits_now().await;
        tokio::task::spawn_blocking(move || {
            if let Err(error) = unpack_layers_with_owner(&layer_paths, &target, owner_shift, limits)
            {
                // Nothing runs from a generation without its marker: the
                // partial tree is only disk taken (#2385).
                if let Err(cleanup) = std::fs::remove_dir_all(&target)
                    && cleanup.kind() != std::io::ErrorKind::NotFound
                {
                    crate::diag!(
                        "warning: could not remove partial image tree {}: {cleanup}",
                        target.display()
                    );
                }
                return Err(error);
            }
            // The marker is the only thing a later pull checks. Flush the
            // unpacked tree before writing it: after a power cut the V02 soak
            // found `.complete` present and `redis-server` empty, and every
            // redeploy failed with "exec format error". `syncfs` waits for
            // every writer on the filesystem, but only this generation's
            // lock is held meanwhile, so it delays this image alone.
            sync_filesystem(&target)?;
            // Measured once here, so `relish images` never walks a tree.
            let bytes = gc::tree_bytes(&target).map_err(|e| ImageError::UnpackFailed {
                digest: "rootfs".to_string(),
                reason: format!("failed to measure the unpacked tree: {e}"),
            })?;
            crate::sesame::identity::atomic_write(&complete, &gc::marker_contents(bytes))?;
            Ok::<(), ImageError>(())
        })
        .await
        .map_err(|e| ImageError::UnpackFailed {
            digest: "join".to_string(),
            reason: e.to_string(),
        })??;
        // The marker was written under the generation's lock, which the
        // collector also takes: nothing can have retired it since.
        self.claim_published(generation).await;
        Ok(())
    }

    /// Hand `generation` to a caller if it is published, recording when.
    /// The marker check and the record share one lock with the collector's
    /// own check-and-retire, so a generation this returns `true` for is never
    /// retired under the caller.
    async fn claim_published(&self, generation: &Path) -> bool {
        let mut handed_out = self.unpacking.handed_out.lock().await;
        if !generation.with_extension("complete").is_file() {
            return false;
        }
        handed_out.insert(generation.to_path_buf(), std::time::Instant::now());
        true
    }

    /// Start a collection pass unless one is running or the last one started
    /// less than `interval` ago. A full image filesystem collects at once.
    /// The pass lasts as long as the returned guard.
    pub async fn start_collection(
        &self,
        interval: Duration,
    ) -> Option<tokio::sync::OwnedMutexGuard<Option<std::time::Instant>>> {
        let mut pass = self
            .unpacking
            .last_collection
            .clone()
            .try_lock_owned()
            .ok()?;
        let due = pass.is_none_or(|started| started.elapsed() >= interval)
            || crate::bun::disk_pressure::FilesystemUsage::measure(&self.store_root)
                .await
                .is_ok_and(|usage| usage.is_pressured());
        if !due {
            return None;
        }
        *pass = Some(std::time::Instant::now());
        Some(pass)
    }

    /// This store's status handle: its unpacked sizes and how its last
    /// collection pass went.
    pub fn status(&self) -> ImageStoreStatus {
        self.unpacking.status.clone()
    }

    /// Run one collection pass over `live`, the generations instances use,
    /// and record how it went at `now` (Unix seconds) for `relish wtf`
    /// (#2524). An `Err` live set means the caller couldn't tell which are
    /// live: nothing is removed, and the pass counts as refused.
    pub async fn run_collection(
        &self,
        live: std::io::Result<HashSet<PathBuf>>,
        grace: Duration,
        now: u64,
    ) -> Option<RootfsGcReport> {
        let live = match live {
            Ok(live) => live,
            Err(error) => {
                crate::diag!("warning: image collection skipped: {error}");
                self.unpacking
                    .status
                    .record(Some(CollectionProblem::Refused), now);
                return None;
            }
        };
        match self.collect_rootfs_garbage(&live, grace).await {
            Ok(report) => {
                self.unpacking.status.record(None, now);
                Some(report)
            }
            Err(error) => {
                crate::diag!("warning: image collection failed: {error}");
                self.unpacking
                    .status
                    .record(Some(CollectionProblem::Failed), now);
                None
            }
        }
    }

    /// Remove every rootfs generation whose canonical path is not in `live`,
    /// then the cached manifests and pin metadata only those generations
    /// needed (#2423).
    ///
    /// A generation handed out by a pull less than `grace` ago is kept, as
    /// is a marker-less tree (an unpack that never finished) younger than
    /// `grace`. Each generation is removed under its own publication lock,
    /// and one an unpack holds is skipped, so the pass never waits for an
    /// unpack and an unpack waits for at most one removal.
    pub async fn collect_rootfs_garbage(
        &self,
        live: &HashSet<PathBuf>,
        grace: Duration,
    ) -> std::io::Result<RootfsGcReport> {
        let live = live.clone();
        let store_root = self.store_root.clone();
        let state = self.unpacking.clone();
        let report = tokio::task::spawn_blocking(move || {
            // Compare canonical paths: the live set comes from bundle
            // markers, which hold the canonical lower directory.
            let live: HashSet<PathBuf> = live
                .into_iter()
                .map(|path| std::fs::canonicalize(&path).unwrap_or(path))
                .collect();
            let mut report = RootfsGcReport::default();
            for generation in gc::generations(&store_root.join("rootfs"))? {
                let canonical = std::fs::canonicalize(&generation).unwrap_or(generation.clone());
                if live.contains(&canonical) {
                    continue;
                }
                let lock = state
                    .generation_locks
                    .blocking_lock()
                    .entry(generation.clone())
                    .or_default()
                    .clone();
                let Ok(_publishing) = lock.try_lock_owned() else {
                    continue; // an unpack is filling or reusing it
                };
                // Checked and retired under one lock: a pull either claims
                // the generation first, and it stays, or finds no marker.
                let published = {
                    let mut handed_out = state.handed_out.blocking_lock();
                    handed_out.retain(|_, at| at.elapsed() < grace);
                    if handed_out.contains_key(&generation) {
                        continue;
                    }
                    gc::retire_marker(&generation)?
                };
                if gc::remove_tree_after(&generation, published, grace)? {
                    if published {
                        report.generations_removed += 1;
                    } else {
                        report.partials_removed += 1;
                    }
                }
            }
            gc::tidy_store(&store_root, grace, &mut report)?;
            Ok::<_, std::io::Error>(report)
        })
        .await
        .map_err(std::io::Error::other)?;
        self.release_generation_locks().await;
        report
    }

    /// The content-addressed rootfs generation directory for a set of
    /// layer blobs (REG5).
    ///
    /// Sits under the tag's rootfs directory, in a `gen-{hash}` subdirectory
    /// keyed by the ordered layer digests. Different content lands in a
    /// different generation, so a concurrent push or a tag move never
    /// clobbers a live container's filesystem.
    pub fn rootfs_generation_path(&self, tag_rootfs: &Path, layer_paths: &[PathBuf]) -> PathBuf {
        let mut hasher = Sha256::new();
        for path in layer_paths {
            // Every blob sits at `{digest}/data`, so the parent directory's
            // name is the layer's sha256 hex — immutable content identity.
            // Hash the ordered set into one generation id.
            let name = path
                .parent()
                .and_then(Path::file_name)
                .unwrap_or_default()
                .to_string_lossy();
            hasher.update(name.as_bytes());
            hasher.update(b"\n");
        }
        let generation = hex::encode(hasher.finalize());
        // Shifted and unshifted trees of the same layers differ on disk.
        match self.owner_shift {
            Some(base) => tag_rootfs.join(format!("gen-{}-owner-{base}", &generation[..16])),
            None => tag_rootfs.join(format!("gen-{}", &generation[..16])),
        }
    }

    /// Path to a cached blob by its SHA-256 digest.
    pub fn blob_path(&self, digest: &str) -> PathBuf {
        // digest is typically "sha256:abcdef..." — strip the algorithm prefix
        let hash = digest.strip_prefix("sha256:").unwrap_or(digest);
        cached_blob_path(&self.store_root, hash)
    }

    /// Path to the unpacked rootfs for an image reference.
    pub fn rootfs_path(&self, image_ref: &ImageReference) -> PathBuf {
        // A colon separates overlayfs lower layers. Digest pins and registry
        // ports contain it, so encode it before this path reaches a mount.
        self.store_root
            .join("rootfs")
            .join(image_ref.registry.replace(':', "%3A"))
            .join(&image_ref.repository)
            .join(image_ref.tag.replace(':', "%3A"))
    }

    /// Path to the cached manifest for an image reference.
    fn manifest_path(&self, image_ref: &ImageReference) -> PathBuf {
        self.store_root
            .join("manifests")
            .join(&image_ref.registry)
            .join(&image_ref.repository)
            .join(format!("{}.json", image_ref.tag))
    }

    /// Pull an image and unpack it into a rootfs directory.
    ///
    /// Returns the unpacked rootfs and the image's config. Caches blobs and
    /// manifests on disk; subsequent pulls of the same image are fast.
    pub async fn pull_and_unpack(&self, image: &str) -> Result<PulledImage, ImageError> {
        let image_ref = ImageReference::parse(image)?;
        // Refuse a reference the registry client can't express before any
        // cluster or cache lookup acts on it.
        image_ref.to_oci_reference()?;

        // Unpacked trees keep their set-id bits, owned by the container id
        // range, so no other local user may reach them (#2412). With an
        // owner shift, container root's group still passes through: runc
        // hands a read-only root straight from here.
        let unpacked = self.store_root.join("rootfs");
        let group = self.owner_shift;
        tokio::task::spawn_blocking(move || super::bundle::close_to_other_users(&unpacked, group))
            .await
            .map_err(std::io::Error::other)
            .and_then(|closed| closed)
            .map_err(|error| ImageError::UnpackFailed {
                digest: "rootfs".to_string(),
                reason: format!("failed to close the unpacked image store: {error}"),
            })?;

        let rootfs = self.rootfs_path(&image_ref);

        // A digest names exact bytes. When this node already holds them,
        // verified, and has unpacked the image, no registry or peer has
        // anything to add: asking anyway is how a burst of cold executors
        // trips an anonymous registry's rate limit (#790).
        if let Some(pulled) = self.pinned_image_from_local(&image_ref, &rootfs).await {
            return Ok(pulled);
        }

        // Cluster-first: if the Pickle catalog knows this image, its
        // layers arrive from peers and unpack from the pickle blob
        // store. This isn't only a bandwidth win — the external client
        // below speaks HTTPS only, so cluster-pushed (plain-HTTP)
        // images can't be deployed any other way.
        let no_build = |platform, offered| {
            ImageError::NoBuild(NoBuildForNode {
                image: image.to_string(),
                platform,
                offered,
            })
        };
        if let Some(source) = self.cluster_source.get() {
            for (repo, tag) in cluster_candidates(&image_ref) {
                match source.fetch_cluster_image(&repo, &tag).await {
                    Ok(Some(blobs)) => {
                        return self.unpack_local(image, &image_ref, blobs, rootfs).await;
                    }
                    Ok(None) => continue,
                    Err(ClusterFetchError::NoBuild { platform, offered }) => {
                        return Err(no_build(platform, offered));
                    }
                    // The catalog knows the image but its layers are
                    // unreachable. Do NOT fall through: `web:v1` on an
                    // external registry is a different image.
                    Err(ClusterFetchError::Failed(reason)) => {
                        return Err(ImageError::LayerPull {
                            digest: format!("{repo}:{tag}"),
                            reason,
                        });
                    }
                }
            }

            // Not a cluster image — try the pull-through cache. A failure
            // falls through to the direct pull: the upstream identity is
            // the same either way, so degrading is safe (and logged). A
            // cached index without this node's platform isn't a failure: by
            // digest, upstream's copy is the same one. A tag may have gained
            // the platform since it was cached, so that one asks upstream.
            match source.fetch_pull_through(&image_ref).await {
                Ok(Some(blobs)) => {
                    return self.unpack_local(image, &image_ref, blobs, rootfs).await;
                }
                Ok(None) => {}
                Err(ClusterFetchError::NoBuild { platform, offered })
                    if image_ref.tag.starts_with("sha256:") =>
                {
                    return Err(no_build(platform, offered));
                }
                Err(reason) => {
                    crate::diag!(
                        "warning: pull-through cache failed for {image}: {reason} — \
                         falling back to a direct pull"
                    );
                }
            }
        }

        // A digest-pinned image may come from a configured mirror first. The
        // digest chain is verified either way, so a failing or dishonest
        // mirror costs time, never integrity.
        let (layers, config) = match self.mirrors.mirror_for(&image_ref) {
            Some(mirror) => match self.fetch_external(&image_ref, &mirror).await {
                Ok(fetched) => fetched,
                // The digest pins the index, so the origin's is the same.
                Err(refused @ ImageError::NoBuild(_)) => return Err(refused),
                Err(reason) => {
                    crate::diag!(
                        "warning: mirror {} failed for {image}: {reason} — \
                         falling back to {}",
                        mirror.registry,
                        image_ref.registry
                    );
                    self.fetch_external(&image_ref, &image_ref).await?
                }
            },
            None => self.fetch_external(&image_ref, &image_ref).await?,
        };
        // Unpack layers into an immutable content-addressed generation
        // (REG5), not the shared tag directory — a re-pull after a tag move
        // gets a fresh generation and can't clobber a running container.
        // Tar extraction is CPU-bound, so it runs on a blocking task.
        let layer_paths: Vec<PathBuf> = layers.iter().map(|l| self.blob_path(&l.digest)).collect();
        let rootfs = self.unpack_to(layer_paths, rootfs).await?;
        Ok(PulledImage { rootfs, config })
    }

    /// Fetch `image`'s verified manifest, config and layer blobs from
    /// `source`, which is either the image's own registry or its mirror.
    /// Cache entries stay keyed by `image`, so both sources fill one cache.
    async fn fetch_external(
        &self,
        image_ref: &ImageReference,
        source: &ImageReference,
    ) -> Result<(Vec<OciDescriptor>, super::image_config::ImageConfig), ImageError> {
        // Keep remote registries on HTTPS. Loopback is the one exception:
        // local development registries and the hermetic test fixture do not
        // need a certificate merely to move bytes within the same host.
        let protocol = if is_loopback_registry(&source.registry) {
            oci_client::client::ClientProtocol::HttpsExcept(vec![source.registry.clone()])
        } else {
            oci_client::client::ClientProtocol::Https
        };

        let client =
            super::oci_pull::registry_client(protocol).map_err(|e| ImageError::ManifestPull {
                image: source.full_reference(),
                reason: format!("cannot build registry client: {e}"),
            })?;
        let auth = oci_client::secrets::RegistryAuth::Anonymous;

        let oci_ref = source.to_oci_reference()?;

        // Verify the raw digest chain before publishing any cache metadata.
        let verified = retry_registry_read(super::oci_pull::METADATA_READ, || {
            super::oci_pull::pull_verified_manifest(&client, &oci_ref, &auth)
        })
        .await
        .map_err(|error| match error {
            // `platform_descriptor`'s answer for an index without this node.
            OciDistributionError::ImageManifestNotFoundError(_) => {
                ImageError::NoBuild(NoBuildForNode {
                    image: image_ref.full_reference(),
                    platform: node_platform(),
                    offered: Vec::new(),
                })
            }
            error => ImageError::ManifestPull {
                image: source.full_reference(),
                reason: error.to_string(),
            },
        })?;
        check_architecture(&verified.config_bytes, &image_ref.full_reference())?;

        // Refuse a layer format nothing here can unpack before fetching it.
        // Only a runtime pull checks: the cache also holds signature images,
        // whose layers aren't tars at all.
        super::oci_pull::check_layer_media_types(&verified.manifest).map_err(|e| {
            ImageError::ManifestPull {
                image: source.full_reference(),
                reason: e.to_string(),
            }
        })?;
        let config = parse_config(&verified.config_bytes, &verified.manifest.config.digest)?;
        if image_ref.tag.starts_with("sha256:") {
            self.remember_pin(&image_ref.tag, &verified).await?;
        }
        let manifest = verified.manifest;

        // Save the manifest for cache validation
        let manifest_path = self.manifest_path(image_ref);
        if let Some(parent) = manifest_path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let manifest_json =
            serde_json::to_string_pretty(&manifest).map_err(|e| ImageError::ManifestPull {
                image: image_ref.full_reference(),
                reason: format!("failed to serialise manifest: {e}"),
            })?;
        tokio::fs::write(&manifest_path, &manifest_json).await?;

        let store = self.blob_store.get().cloned().unwrap_or_else(|| {
            std::sync::Arc::new(crate::pickle::store::BlobStore::new(
                self.store_root.clone(),
            ))
        });
        let layer_error = |digest: &str, reason: String| ImageError::LayerPull {
            digest: digest.to_string(),
            reason,
        };
        // Layers already held, re-verified: a corrupt one is removed and
        // returns its bytes to the budget before the room check below.
        let mut missing = Vec::new();
        for layer in &manifest.layers {
            let digest = &layer.digest;
            let expected = crate::pickle::types::Digest::new(digest)
                .map_err(|error| layer_error(digest, error.to_string()))?;
            let cached_store = store.clone();
            let cached =
                tokio::task::spawn_blocking(move || cached_store.revalidate_blob(&expected))
                    .await
                    .map_err(|error| layer_error(digest, error.to_string()))?
                    .map_err(|error| layer_error(digest, error.to_string()))?;
            if cached {
                let actual = tokio::fs::metadata(self.blob_path(digest)).await?.len();
                if u64::try_from(layer.size).ok() != Some(actual) {
                    return Err(layer_error(
                        digest,
                        format!(
                            "layer size mismatch: expected {}, received {actual}",
                            layer.size
                        ),
                    ));
                }
            } else {
                missing.push(layer);
            }
        }

        // The manifest says how much the missing layers need. Refuse an image
        // that can't fit before asking for a single byte of it (#2424).
        // check_layer_sizes already refused negative sizes and overflow.
        let needed = missing
            .iter()
            .map(|layer| layer.size.max(0) as u64)
            .sum::<u64>();
        super::oci_pull::check_room(&store, &image_ref.full_reference(), needed).map_err(
            |error| ImageError::LayerPull {
                digest: image_ref.full_reference(),
                reason: error.to_string(),
            },
        )?;

        // Each layer streams to an upload file while it is hashed, and is
        // published only once its digest and size match the manifest.
        for layer in missing {
            super::oci_pull::pull_layer_to_store(&client, &oci_ref, layer, &store)
                .await
                .map_err(|error| layer_error(&layer.digest, error.to_string()))?;
        }
        Ok((manifest.layers, config))
    }

    /// Where verified registry metadata (an index, a manifest or a config)
    /// named by `digest` lives. `None` for anything but a well-formed sha256
    /// digest, so a descriptor's digest can never steer the path.
    fn metadata_path(&self, digest: &str) -> Option<PathBuf> {
        let hex = digest.strip_prefix("sha256:")?;
        let well_formed = hex.len() == 64
            && hex
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
        well_formed.then(|| self.store_root.join("metadata").join("sha256").join(hex))
    }

    /// The metadata stored under `digest`, only if its bytes still hash to
    /// it (and have the descriptor's size, when there is one). Anything else
    /// is a miss, and the pull asks the registry as before.
    async fn read_metadata(&self, digest: &str, size: Option<i64>) -> Option<Vec<u8>> {
        let path = self.metadata_path(digest)?;
        let bytes = tokio::fs::read(&path).await.ok()?;
        match super::oci_pull::verify(&bytes, digest, size) {
            Ok(()) => Some(bytes),
            Err(error) => {
                crate::diag!(
                    "warning: ignoring local image metadata {}: {error}",
                    path.display()
                );
                None
            }
        }
    }

    /// Keep `bytes` under the digest that names them, after checking that
    /// it does. The write is atomic, so a crash leaves a miss, never a torn
    /// file that a later read would have to reject.
    async fn store_metadata(&self, digest: &str, bytes: Vec<u8>) -> Result<(), ImageError> {
        let Some(path) = self.metadata_path(digest) else {
            return Ok(());
        };
        super::oci_pull::verify(&bytes, digest, None).map_err(|error| {
            ImageError::ManifestPull {
                image: digest.to_string(),
                reason: error.to_string(),
            }
        })?;
        tokio::task::spawn_blocking(move || {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            crate::sesame::identity::atomic_write(&path, &bytes)
        })
        .await
        .map_err(std::io::Error::other)??;
        Ok(())
    }

    /// Keep the raw bytes a pinned pull verified: the root the pin names
    /// (an index or a manifest), the platform manifest an index led to, and
    /// the config. Together they let the next pull resolve the pin locally.
    async fn remember_pin(
        &self,
        pin: &str,
        verified: &super::oci_pull::VerifiedImageManifest,
    ) -> Result<(), ImageError> {
        if let Some(index) = &verified.index_bytes {
            self.store_metadata(pin, index.clone()).await?;
        }
        self.store_metadata(&verified.digest, verified.manifest_bytes.clone())
            .await?;
        self.store_metadata(
            &verified.manifest.config.digest,
            verified.config_bytes.clone(),
        )
        .await
    }

    /// Resolve a digest-pinned image entirely from local storage: the pinned
    /// root, the platform manifest and the config, each re-verified against
    /// the digest that names it, and a rootfs generation that finished
    /// unpacking. `None` sends the pull to the registry as before. A tag is
    /// never resolved here: only a digest says which bytes are right.
    async fn pinned_image_from_local(
        &self,
        image_ref: &ImageReference,
        rootfs: &Path,
    ) -> Option<PulledImage> {
        use oci_client::manifest::OciManifest;
        if !image_ref.tag.starts_with("sha256:") {
            return None;
        }
        let root = self.read_metadata(&image_ref.tag, None).await?;
        let manifest = match super::oci_pull::parse_manifest(&root).ok()? {
            OciManifest::Image(manifest) => manifest,
            OciManifest::ImageIndex(index) => {
                let architecture =
                    super::oci_pull::linux_architecture(std::env::consts::ARCH).ok()?;
                let descriptor = super::oci_pull::platform_descriptor(&index, architecture).ok()?;
                let bytes = self
                    .read_metadata(&descriptor.digest, Some(descriptor.size))
                    .await?;
                match super::oci_pull::parse_manifest(&bytes).ok()? {
                    OciManifest::Image(manifest) => manifest,
                    OciManifest::ImageIndex(_) => return None,
                }
            }
        };
        super::oci_pull::check_layer_sizes(&manifest).ok()?;
        let config_bytes = self
            .read_metadata(&manifest.config.digest, Some(manifest.config.size))
            .await?;
        let config = parse_config(&config_bytes, &manifest.config.digest).ok()?;
        let layer_paths: Vec<PathBuf> = manifest
            .layers
            .iter()
            .map(|layer| self.blob_path(&layer.digest))
            .collect();
        // The generation is named by the verified layer digests, and its
        // marker is written only after the unpacked tree is flushed: the
        // same proof a registry pull relies on before reusing it.
        let generation = self.rootfs_generation_path(rootfs, &layer_paths);
        if !self.claim_published(&generation).await {
            return None;
        }
        Some(PulledImage {
            rootfs: generation,
            config,
        })
    }

    /// Unpack blobs the cluster already holds, re-checking the config
    /// blob's digest: it decides what the container runs, and as whom.
    ///
    /// For a digest pin, the index, manifest and config are then kept as pin
    /// metadata, as a direct pull keeps them, so the next start of this
    /// image needs neither the catalogue nor the council leader (#2421).
    async fn unpack_local(
        &self,
        image: &str,
        image_ref: &ImageReference,
        blobs: LocalImageBlobs,
        rootfs: PathBuf,
    ) -> Result<PulledImage, ImageError> {
        let bytes = tokio::fs::read(&blobs.config).await?;
        let actual = format!("sha256:{}", sha256_hex(&bytes));
        if actual != blobs.config_digest {
            return Err(ImageError::DigestMismatch {
                digest: blobs.config_digest.clone(),
                expected: blobs.config_digest,
                actual,
            });
        }
        let config = parse_config(&bytes, &blobs.config_digest)?;
        check_architecture(&bytes, image)?;
        let rootfs = self.unpack_to(blobs.layers, rootfs).await?;
        if image_ref.tag.starts_with("sha256:") {
            let metadata = [blobs.index, blobs.manifest]
                .into_iter()
                .flatten()
                .map(|blob| (blob.digest, blob.path));
            for (digest, path) in metadata {
                // A cache, not the pull: a miss only means the next start
                // asks the source again.
                let stored = match tokio::fs::read(&path).await {
                    Ok(bytes) => self.store_metadata(&digest, bytes).await,
                    Err(error) => Err(error.into()),
                };
                if let Err(error) = stored {
                    crate::diag!("warning: could not keep pin metadata {digest}: {error}");
                }
            }
            if let Err(error) = self.store_metadata(&blobs.config_digest, bytes).await {
                crate::diag!("warning: could not keep pin metadata for {image_ref:?}: {error}");
            }
        }
        Ok(PulledImage { rootfs, config })
    }
}

/// Flush every dirty page of the filesystem holding `path` to disk.
#[cfg(target_os = "linux")]
fn sync_filesystem(path: &Path) -> std::io::Result<()> {
    let directory = std::fs::File::open(path)?;
    nix::unistd::syncfs(&directory).map_err(std::io::Error::from)
}

/// Flush every dirty page to disk. macOS has no per-filesystem sync.
#[cfg(not(target_os = "linux"))]
fn sync_filesystem(_path: &Path) -> std::io::Result<()> {
    nix::unistd::sync();
    Ok(())
}

/// Parse a digest-verified config blob.
fn parse_config(
    bytes: &[u8],
    digest: &str,
) -> Result<super::image_config::ImageConfig, ImageError> {
    super::image_config::ImageConfig::from_json(bytes).map_err(|e| ImageError::InvalidConfig {
        digest: digest.to_string(),
        reason: e.to_string(),
    })
}

/// What this node runs, as an image index names it.
fn node_platform() -> String {
    let architecture = std::env::consts::ARCH;
    let name = super::oci_pull::linux_architecture(architecture).unwrap_or(architecture);
    format!("linux/{name}")
}

/// The architecture an image's config declares, as an image index spells it
/// (`amd64`, not `x86_64`). `None` when it declares none.
pub(crate) fn declared_architecture(config: &[u8]) -> Option<String> {
    #[derive(serde::Deserialize)]
    struct Declared {
        #[serde(default)]
        architecture: String,
    }
    let Declared { architecture } = serde_json::from_slice(config).ok()?;
    let name = super::oci_pull::linux_architecture(&architecture).unwrap_or(&architecture);
    (!name.is_empty()).then(|| name.to_string())
}

/// Whether a node of architecture `node` runs an image that declares
/// `declared`. A node asks this of every image before it unpacks it, and a
/// build asks it of its own result (#3376).
///
/// The 32-bit half of a node's own family passes, since its kernel may well
/// run it.
pub(crate) fn architecture_runs_on(declared: &str, node: &str) -> bool {
    declared == node || matches!((node, declared), ("amd64", "386") | ("arm64", "arm"))
}

/// Refuse an image whose config says it was built for an architecture this
/// node can't run (#3376). An index is matched against the node before it
/// gets here; a single-platform image has only its config to go by, and
/// would otherwise unpack and then fail every `exec`. A config that names no
/// architecture passes.
fn check_architecture(config: &[u8], image: &str) -> Result<(), ImageError> {
    let platform = node_platform();
    let node = platform.trim_start_matches("linux/");
    match declared_architecture(config) {
        Some(declared) if !architecture_runs_on(&declared, node) => {
            Err(ImageError::NoBuild(NoBuildForNode {
                image: image.to_string(),
                platform,
                offered: offered_platforms([("linux", declared.as_str())]),
            }))
        }
        _ => Ok(()),
    }
}

/// Repository/tag candidates to try against the Pickle catalog for a
/// parsed image reference.
///
/// Parsing normalises `web:v1` to `docker.io/library/web:v1`, but the
/// catalog stores whatever repository the pusher used in the URL path
/// (`/v2/web/manifests/v1` → `web`). So for Docker Hub shorthand we
/// try the bare name first, then the normalised form. Explicit
/// registries can't be pushed to Pickle under that name — no
/// candidates (the pull-through cache handles them separately).
pub fn cluster_candidates(image_ref: &ImageReference) -> Vec<(String, String)> {
    if image_ref.registry != "docker.io" {
        return Vec::new();
    }
    let mut candidates = Vec::new();
    if let Some(bare) = image_ref.repository.strip_prefix("library/") {
        candidates.push((bare.to_string(), image_ref.tag.clone()));
    }
    candidates.push((image_ref.repository.clone(), image_ref.tag.clone()));
    candidates
}

/// Compute the SHA-256 hex digest of some data.
fn sha256_hex(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hex::encode(hasher.finalize())
}

/// A layer blob as a tar stream, whichever way it was compressed (#2465).
///
/// The layer's first bytes decide: `1f 8b` is gzip, `28 b5 2f fd` is zstd,
/// and `ustar` at offset 257 (or an all-zero first block, an empty tar) is a
/// plain tar. Cluster and pull-through blobs arrive as paths with no media
/// type, so the bytes are the only evidence every path shares.
fn layer_reader(file: std::fs::File, digest: &str) -> Result<Box<dyn std::io::Read>, ImageError> {
    use std::io::BufRead;
    let failed = |reason: String| ImageError::UnpackFailed {
        digest: digest.to_string(),
        reason,
    };
    let mut reader = std::io::BufReader::with_capacity(64 * 1024, file);
    let head = reader
        .fill_buf()
        .map_err(|e| failed(format!("failed to read layer blob: {e}")))?;
    if head.starts_with(&[0x1f, 0x8b]) {
        return Ok(Box::new(flate2::read::GzDecoder::new(reader)));
    }
    if head.starts_with(&[0x28, 0xb5, 0x2f, 0xfd]) {
        let decoder = zstd::stream::read::Decoder::with_buffer(reader)
            .map_err(|e| failed(format!("failed to start zstd decoder: {e}")))?;
        return Ok(Box::new(decoder));
    }
    let ustar = head.get(257..262) == Some(b"ustar".as_slice());
    let empty_tar = head.len() >= 512 && head[..512].iter().all(|byte| *byte == 0);
    if ustar || empty_tar {
        return Ok(Box::new(reader));
    }
    let start: Vec<String> = head
        .iter()
        .take(4)
        .map(|byte| format!("{byte:02x}"))
        .collect();
    Err(failed(format!(
        "unsupported layer compression: the layer starts with {}; \
         a layer must be a tar, compressed with gzip or zstd or not at all",
        start.join(" ")
    )))
}

/// Unpack OCI image layers (tarballs, gzip- or zstd-compressed or plain)
/// into a rootfs directory.
///
/// Layers are applied base-first (index 0 is the bottom layer).
/// Handles OCI whiteout files (see the `whiteout` module):
/// - `.wh.<name>` — delete `<name>` from a lower layer
/// - `.wh..wh..opq` — clear the directory of lower-layer entries (opaque
///   whiteout)
///
/// A whiteout never follows a symlink, and never removes an entry of its
/// own layer, wherever it sits in the layer's tar.
pub fn unpack_layers(layer_paths: &[PathBuf], rootfs: &Path) -> Result<(), ImageError> {
    unpack_layers_with_owner(layer_paths, rootfs, None, UnpackLimits::default())
}

/// [`unpack_layers`], optionally shifting every entry's owner by
/// `owner_shift` (the layer's uid 0 becomes host uid `owner_shift`), and
/// failing once the layers together pass either of `limits`. A failed
/// unpack leaves what it had written; the caller removes it.
pub fn unpack_layers_with_owner(
    layer_paths: &[PathBuf],
    rootfs: &Path,
    owner_shift: Option<u32>,
    limits: UnpackLimits,
) -> Result<(), ImageError> {
    // Clear and recreate rootfs
    if rootfs.exists() {
        std::fs::remove_dir_all(rootfs).map_err(|e| ImageError::UnpackFailed {
            digest: "rootfs".to_string(),
            reason: format!("failed to clear rootfs: {e}"),
        })?;
    }
    std::fs::create_dir_all(rootfs).map_err(|e| ImageError::UnpackFailed {
        digest: "rootfs".to_string(),
        reason: format!("failed to create rootfs: {e}"),
    })?;

    let (mut bytes, mut entries) = (0u64, 0u64);
    for layer_path in layer_paths {
        let digest = layer_path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();

        let file = std::fs::File::open(layer_path).map_err(|e| ImageError::UnpackFailed {
            digest: digest.clone(),
            reason: format!("failed to open layer blob: {e}"),
        })?;

        let mut archive = tar::Archive::new(layer_reader(file, &digest)?);
        archive.set_preserve_permissions(true);
        archive.set_unpack_xattrs(true);
        archive.set_overwrite(true);

        // What this layer has unpacked so far: its own whiteouts spare these.
        let mut written = LayerEntries::default();
        for entry_result in archive.entries().map_err(|e| ImageError::UnpackFailed {
            digest: digest.clone(),
            reason: format!("failed to read tar entries: {e}"),
        })? {
            let mut entry = entry_result.map_err(|e| ImageError::UnpackFailed {
                digest: digest.clone(),
                reason: format!("failed to read tar entry: {e}"),
            })?;
            // Count before writing: the entry that crosses a ceiling is
            // never written. `size` is the expanded size of a sparse file.
            entries += 1;
            bytes = bytes.saturating_add(entry.size());
            if entries > limits.max_entries {
                return Err(ImageError::UnpackFailed {
                    digest,
                    reason: format!(
                        "the image has more than {} entries, the unpack ceiling",
                        limits.max_entries
                    ),
                });
            }
            if bytes > limits.max_bytes {
                return Err(ImageError::UnpackFailed {
                    digest,
                    reason: format!(
                        "the image expands past the unpack ceiling of {} bytes",
                        limits.max_bytes
                    ),
                });
            }

            let path = entry.path().map_err(|e| ImageError::UnpackFailed {
                digest: digest.clone(),
                reason: format!("failed to read entry path: {e}"),
            })?;
            let path = path.to_path_buf();

            match LayerEntry::classify(&path) {
                LayerEntry::Ordinary => {}
                LayerEntry::Whiteout(marker) => {
                    whiteout::apply(rootfs, &marker, &written).map_err(|e| {
                        ImageError::UnpackFailed {
                            digest: digest.clone(),
                            reason: format!("failed to apply whiteout {}: {e}", path.display()),
                        }
                    })?;
                    continue;
                }
                LayerEntry::Unsafe => {
                    crate::diag!(
                        "image: skipping whiteout with unsafe path {}",
                        path.display()
                    );
                    continue;
                }
            }

            // Skip device nodes (can't create without root)
            let entry_type = entry.header().entry_type();
            if entry_type == tar::EntryType::Block || entry_type == tar::EntryType::Char {
                continue;
            }

            // tar 0.4.47 sets a directory's mtime by opening the directory
            // read-only (through filetime), which fails for a rootless Bun
            // when the layer gives it no read bit (`0311`). tar 0.4.46 never
            // set it here, and in the usual order, a directory before its
            // entries, writing those entries changes it anyway. Files keep
            // theirs.
            if entry_type.is_dir() {
                entry.set_preserve_mtime(false);
            }

            // Unpack the entry
            let unpacked = entry
                .unpack_in(rootfs)
                .map_err(|e| ImageError::UnpackFailed {
                    digest: digest.clone(),
                    reason: format!("failed to unpack {}: {e}", path.display()),
                })?;
            if unpacked && let Some(relative) = whiteout::relative_path(&path) {
                written.insert(relative);
            }
            if let Some(base) = owner_shift
                && unpacked
            {
                shift_owner(&entry, rootfs, &path, base).map_err(|reason| {
                    ImageError::UnpackFailed {
                        digest: digest.clone(),
                        reason: format!("failed to set owner of {}: {reason}", path.display()),
                    }
                })?;
            }
        }
    }

    if let Some(base) = owner_shift {
        own_implicit_directories(rootfs, base).map_err(|e| ImageError::UnpackFailed {
            digest: "rootfs".to_string(),
            reason: format!("failed to set owner of implicit directories: {e}"),
        })?;
    }
    Ok(())
}

/// Hand everything the unpacker created on its own (the rootfs itself, and
/// parent directories a layer never listed) to container root.
///
/// Every listed entry already has an owner at or above `base`, so anything
/// below it was created by us, as host root.
fn own_implicit_directories(rootfs: &Path, base: u32) -> std::io::Result<()> {
    use std::os::unix::fs::MetadataExt;

    let mut pending = vec![rootfs.to_path_buf()];
    while let Some(path) = pending.pop() {
        let metadata = std::fs::symlink_metadata(&path)?;
        if metadata.uid() < base || metadata.gid() < base {
            std::os::unix::fs::lchown(&path, Some(base), Some(base))?;
        }
        if metadata.is_dir() {
            for entry in std::fs::read_dir(&path)? {
                pending.push(entry?.path());
            }
        }
    }
    Ok(())
}

/// Give an unpacked entry its layer owner, shifted into the node's
/// container id range.
///
/// `chown` clears set-id bits on regular files, so the mode is restored
/// afterwards. Symlinks, including hard links to one, are re-owned
/// without following them.
fn shift_owner<R: std::io::Read>(
    entry: &tar::Entry<'_, R>,
    rootfs: &Path,
    path: &Path,
    base: u32,
) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;

    let header = entry.header();
    let shifted = |id: u64| -> Result<u32, String> {
        u32::try_from(id)
            .ok()
            .filter(|id| *id < super::userns::CONTAINER_ID_COUNT)
            .map(|id| base + id)
            .ok_or_else(|| format!("owner id {id} is outside the container range"))
    };
    let uid = shifted(header.uid().map_err(|e| e.to_string())?)?;
    let gid = shifted(header.gid().map_err(|e| e.to_string())?)?;
    let target = rootfs.join(whiteout::relative_path(path).ok_or("unsafe path")?);
    std::os::unix::fs::lchown(&target, Some(uid), Some(gid)).map_err(|e| e.to_string())?;
    // Ask the disk, not the header: a hard link to a symlink is a symlink
    // too, and `set_permissions` follows it. Its text resolves from the
    // new link's directory, so `d/a -> ../x` (inside) hard-linked to `h`
    // points out of the rootfs.
    let on_disk = std::fs::symlink_metadata(&target).map_err(|e| e.to_string())?;
    if !on_disk.file_type().is_symlink() {
        let mode = header.mode().map_err(|e| e.to_string())?;
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(mode & 0o7777))
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Check if a string looks like an image reference rather than a filesystem path.
///
/// Image references contain `:` (tag separator) or don't start with `/`.
/// Filesystem paths start with `/` or `.`.
pub fn looks_like_image_ref(s: &str) -> bool {
    if s.is_empty() {
        return false;
    }
    // Absolute paths are not image refs
    if s.starts_with('/') || s.starts_with('.') {
        return false;
    }
    // If it doesn't start with / or ., it's likely an image reference
    // (e.g. "alpine", "alpine:latest", "ghcr.io/org/image:v1")
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::extract::{Request, State};
    use axum::http::{Response, StatusCode, header};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio_util::sync::CancellationToken;

    // -- cluster_candidates ------------------------------------------------

    #[test]
    fn cluster_candidates_bare_name_tries_bare_then_normalised() {
        let r = ImageReference::parse("web:v1").unwrap();
        assert_eq!(
            cluster_candidates(&r),
            vec![
                ("web".to_string(), "v1".to_string()),
                ("library/web".to_string(), "v1".to_string()),
            ]
        );
    }

    #[test]
    fn cluster_candidates_user_repo_uses_repository_as_is() {
        let r = ImageReference::parse("team/app:v2").unwrap();
        assert_eq!(
            cluster_candidates(&r),
            vec![("team/app".to_string(), "v2".to_string())]
        );
    }

    #[test]
    fn cluster_candidates_explicit_registry_has_none() {
        let r = ImageReference::parse("ghcr.io/org/app:v1").unwrap();
        assert!(cluster_candidates(&r).is_empty());
    }

    // -- ImageReference::parse -------------------------------------------------

    #[test]
    fn parse_bare_name_adds_docker_hub_library() {
        let r = ImageReference::parse("alpine").unwrap();
        assert_eq!(r.registry, "docker.io");
        assert_eq!(r.repository, "library/alpine");
        assert_eq!(r.tag, "latest");
    }

    #[test]
    fn parse_name_with_tag() {
        let r = ImageReference::parse("alpine:3.19").unwrap();
        assert_eq!(r.registry, "docker.io");
        assert_eq!(r.repository, "library/alpine");
        assert_eq!(r.tag, "3.19");
    }

    #[test]
    fn parse_user_repo() {
        let r = ImageReference::parse("myuser/myimage:v1").unwrap();
        assert_eq!(r.registry, "docker.io");
        assert_eq!(r.repository, "myuser/myimage");
        assert_eq!(r.tag, "v1");
    }

    #[test]
    fn parse_custom_registry() {
        let r = ImageReference::parse("ghcr.io/org/image:sha").unwrap();
        assert_eq!(r.registry, "ghcr.io");
        assert_eq!(r.repository, "org/image");
        assert_eq!(r.tag, "sha");
    }

    #[test]
    fn parse_registry_with_port() {
        let r = ImageReference::parse("localhost:5000/myimage:v1").unwrap();
        assert_eq!(r.registry, "localhost:5000");
        assert_eq!(r.repository, "myimage");
        assert_eq!(r.tag, "v1");
    }

    #[test]
    fn parse_empty_string_errors() {
        assert!(ImageReference::parse("").is_err());
        assert!(ImageReference::parse("   ").is_err());
    }

    /// IMG1: a digest-pinned reference carries the digest in the tag
    /// position and round-trips through the OCI reference parser.
    #[test]
    fn parse_digest_pinned_reference() {
        let digest = format!("sha256:{}", "a".repeat(64));
        let r = ImageReference::parse(&format!("myapp@{digest}")).unwrap();
        assert_eq!(r.registry, "docker.io");
        assert_eq!(r.repository, "library/myapp");
        assert_eq!(r.tag, digest);
        assert_eq!(
            r.full_reference(),
            format!("docker.io/library/myapp@{digest}")
        );
        assert!(r.to_oci_reference().is_ok());
    }

    /// F03 U1: a reference bound at apply keeps its tag for people to read
    /// and its digest for the pull (`nginx:1.27@sha256:…`). The digest
    /// decides what's pulled; the tag must not leak into the repository.
    #[test]
    fn parse_tag_and_digest_reference() {
        let digest = format!("sha256:{}", "b".repeat(64));
        for (input, registry, repository) in [
            ("nginx:1.27", "docker.io", "library/nginx"),
            ("acme/web:v2", "docker.io", "acme/web"),
            ("ghcr.io/org/app:v1", "ghcr.io", "org/app"),
            ("localhost:5000/app:v1", "localhost:5000", "app"),
        ] {
            let r = ImageReference::parse(&format!("{input}@{digest}")).unwrap();
            assert_eq!(r.registry, registry, "{input}");
            assert_eq!(r.repository, repository, "{input}");
            assert_eq!(r.tag, digest, "{input}");
            assert!(r.to_oci_reference().is_ok(), "{input}");
        }
    }

    /// The tag a bound reference carries is kept beside the digest, so the
    /// pull-through cache can remember it; a plain pin or tag has none.
    #[test]
    fn a_bound_reference_keeps_its_tag_aside() {
        let digest = format!("sha256:{}", "b".repeat(64));
        let bound = ImageReference::parse(&format!("localhost:5000/app:v1@{digest}")).unwrap();
        assert_eq!(bound.bound_tag.as_deref(), Some("v1"));
        let pinned = ImageReference::parse(&format!("localhost:5000/app@{digest}")).unwrap();
        assert_eq!(pinned.bound_tag, None);
        assert_eq!(ImageReference::parse("app:v1").unwrap().bound_tag, None);
    }

    /// A port in the registry is not a tag, with or without a digest.
    #[test]
    fn parse_registry_port_with_digest_and_no_tag() {
        let digest = format!("sha256:{}", "c".repeat(64));
        let r = ImageReference::parse(&format!("localhost:5000/app@{digest}")).unwrap();
        assert_eq!(r.registry, "localhost:5000");
        assert_eq!(r.repository, "app");
        assert_eq!(r.tag, digest);
    }

    // -- Store path construction -----------------------------------------------

    #[test]
    fn registry_and_runtime_share_blobs() {
        let root = tempfile::tempdir().unwrap();
        let image = ImageStore::new(root.path().to_path_buf());
        let registry = crate::pickle::store::BlobStore::new(root.path());
        let bytes = b"shared layer";
        let digest = crate::pickle::store::compute_sha256(bytes);
        registry.write_blob(bytes, &digest).unwrap();
        assert_eq!(
            std::fs::read(image.blob_path(digest.as_str())).unwrap(),
            bytes
        );
        assert_eq!(
            image.blob_path(digest.as_str()),
            registry.blob_path(&digest)
        );
    }

    #[test]
    fn registry_layer_generations_use_digest_instead_of_the_data_filename() {
        let store = ImageStore::new(PathBuf::from("/tmp/images"));
        let root = Path::new("/rootfs/tag");
        let first = store.rootfs_generation_path(root, &[PathBuf::from("/blobs/aaaa/data")]);
        let second = store.rootfs_generation_path(root, &[PathBuf::from("/blobs/bbbb/data")]);
        assert_ne!(first, second);
    }

    #[test]
    fn rootfs_generation_path_matches_its_known_answer() {
        let store = ImageStore::new(PathBuf::from("/tmp/images"));
        let generation = store.rootfs_generation_path(
            Path::new("/rootfs/tag"),
            &[
                PathBuf::from("/blobs/aaaa/data"),
                PathBuf::from("/blobs/bbbb/data"),
            ],
        );
        // The first 16 hex digits of SHA-256("aaaa\nbbbb\n").
        assert_eq!(generation, Path::new("/rootfs/tag/gen-1200d291bac880a1"));
    }

    #[test]
    fn layer_sha256_hex_matches_the_fips_known_answer() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn digest_pinned_rootfs_paths_are_safe_for_overlayfs() {
        let store = ImageStore::new(PathBuf::from("/var/lib/reliaburger/images"));
        let reference =
            ImageReference::parse(&format!("localhost:5000/demo@sha256:{}", "a".repeat(64)))
                .unwrap();
        let path = store.rootfs_path(&reference);
        assert!(!path.to_string_lossy().contains(':'));
        assert!(path.to_string_lossy().contains("localhost%3A5000"));
        assert!(path.to_string_lossy().contains("sha256%3A"));
    }

    #[test]
    fn blob_path_from_digest() {
        let store = ImageStore::new(PathBuf::from("/tmp/images"));
        let path = store.blob_path("sha256:abc123");
        assert_eq!(path, PathBuf::from("/tmp/images/blobs/sha256/abc123/data"));
    }

    #[test]
    fn blob_path_without_prefix() {
        let store = ImageStore::new(PathBuf::from("/tmp/images"));
        let path = store.blob_path("abc123");
        assert_eq!(path, PathBuf::from("/tmp/images/blobs/sha256/abc123/data"));
    }

    /// REG5: two different layer sets for the same tag land in *different*
    /// content-addressed generation directories, so a tag move or a
    /// concurrent push can't clobber a running container's rootfs. The same
    /// layer set is stable across calls and reused after publication.
    #[test]
    fn rootfs_generations_are_content_addressed_and_isolated() {
        let store = ImageStore::new(PathBuf::from("/tmp/images"));
        let tag_rootfs = PathBuf::from("/tmp/images/rootfs/docker.io/library/web/v1");

        let gen_a = store.rootfs_generation_path(
            &tag_rootfs,
            &[
                PathBuf::from("/b/sha256/aaaa/data"),
                PathBuf::from("/b/sha256/bbbb/data"),
            ],
        );
        let gen_a_again = store.rootfs_generation_path(
            &tag_rootfs,
            &[
                PathBuf::from("/b/sha256/aaaa/data"),
                PathBuf::from("/b/sha256/bbbb/data"),
            ],
        );
        let gen_b = store.rootfs_generation_path(
            &tag_rootfs,
            &[
                PathBuf::from("/b/sha256/cccc/data"),
                PathBuf::from("/b/sha256/dddd/data"),
            ],
        );

        assert_eq!(gen_a, gen_a_again, "same content must be stable");
        assert_ne!(gen_a, gen_b, "different content must not share a rootfs");
        assert!(gen_a.starts_with(&tag_rootfs));
        assert!(gen_b.starts_with(&tag_rootfs));
    }

    #[tokio::test]
    async fn repeated_unpack_reuses_live_generation_without_clearing_it() {
        let tmp = tempfile::tempdir().unwrap();
        let layer = tmp.path().join("layer.tar.gz");
        create_test_layer(&layer, &[("bin/tool", b"original")]);
        let store = ImageStore::new(tmp.path().join("store"));
        let tag_root = tmp.path().join("rootfs/tag");

        let generation = store
            .unpack_to(vec![layer.clone()], tag_root.clone())
            .await
            .unwrap();
        std::fs::write(generation.join("live-sentinel"), b"still mounted").unwrap();

        let same = store.unpack_to(vec![layer], tag_root).await.unwrap();
        assert_eq!(same, generation);
        assert!(
            generation.join("live-sentinel").exists(),
            "a repeated pull must not clear a generation used by a running container"
        );
    }

    /// A layer blob at `{root}/{digest}/data`, the shape the store gives
    /// every blob: the generation id hashes the parent directory's name.
    fn blob_layer(root: &Path, digest: &str, files: &[(&str, &[u8])]) -> PathBuf {
        let layer = root.join("blobs").join(digest).join("data");
        std::fs::create_dir_all(layer.parent().unwrap()).unwrap();
        create_test_layer(&layer, files);
        layer
    }

    /// How long a test waits before calling a call hung. Not a speed
    /// budget: a real unpack flushes the filesystem, which a loaded host can
    /// stretch to seconds (#3046), so these tests prove their claims by
    /// ordering or by request counts instead. Under nextest's 60 s kill, so
    /// the test's own message is what's reported.
    const HANG_GUARD: Duration = Duration::from_secs(45);

    #[tokio::test]
    async fn a_published_generation_is_returned_while_another_unpack_holds_the_lock() {
        let tmp = tempfile::tempdir().unwrap();
        let layer = blob_layer(tmp.path(), "aaaa", &[("bin/tool", b"tool")]);
        let store = ImageStore::new(tmp.path().join("store"));
        let tag_root = tmp.path().join("store/rootfs/docker.io/acme/web/v1");
        let generation = store
            .unpack_to(vec![layer.clone()], tag_root.clone())
            .await
            .unwrap();

        // Something holds the generation's own lock, as a collection pass
        // or a second pull of it would.
        let lock = store.generation_lock(&generation).await;
        let _busy = lock.lock().await;
        // The lock stays held until the end of the test, so a call that
        // waited for it would never return: finishing at all proves it
        // didn't wait. The timeout only turns that hang into a failure.
        let again = tokio::time::timeout(HANG_GUARD, store.unpack_to(vec![layer], tag_root)).await;

        assert!(
            matches!(&again, Ok(Ok(path)) if *path == generation),
            "{again:?}"
        );
    }

    #[tokio::test]
    async fn an_unpack_of_one_image_does_not_wait_for_another() {
        let tmp = tempfile::tempdir().unwrap();
        let slow = blob_layer(tmp.path(), "aaaa", &[("bin/a", b"a")]);
        let other = blob_layer(tmp.path(), "bbbb", &[("bin/b", b"b")]);
        let store = ImageStore::new(tmp.path().join("store"));
        let tag_root = tmp.path().join("store/rootfs/docker.io/acme/web/v1");
        // The slow image's unpack holds its generation's lock throughout.
        let slow_generation = store.rootfs_generation_path(&tag_root, &[slow]);
        let lock = store.generation_lock(&slow_generation).await;
        let unpacking = lock.lock().await;

        // The other image's unpack extracts, flushes and measures a real
        // tree; on macOS the flush is a whole-system `sync()`, which on a
        // busy host takes seconds (#3046). So the proof is ordering, not
        // speed: it finishes while the slow lock is still held, which it
        // couldn't if it waited for it. The timeout only catches a hang.
        let unpacked =
            tokio::time::timeout(HANG_GUARD, store.unpack_to(vec![other], tag_root)).await;

        assert!(matches!(unpacked, Ok(Ok(_))), "{unpacked:?}");
        assert!(
            lock.try_lock().is_err(),
            "the slow unpack's lock was still held when the other finished"
        );
        drop(unpacking);
    }

    #[tokio::test]
    async fn the_collector_skips_a_generation_being_unpacked() {
        let tmp = tempfile::tempdir().unwrap();
        let store = ImageStore::new(tmp.path().join("store"));
        let partial = tmp
            .path()
            .join("store/rootfs/docker.io/acme/web/v1/gen-0123456789abcdef");
        std::fs::create_dir_all(partial.join("bin")).unwrap();
        let lock = store.generation_lock(&partial).await;
        let unpacking = lock.lock().await;

        let report = store
            .collect_rootfs_garbage(&HashSet::new(), Duration::ZERO)
            .await
            .unwrap();
        assert!(partial.exists(), "a tree an unpack is filling stays");
        assert_eq!(report.partials_removed, 0);

        drop(unpacking);
        drop(lock);
        let report = store
            .collect_rootfs_garbage(&HashSet::new(), Duration::ZERO)
            .await
            .unwrap();
        assert!(!partial.exists());
        assert_eq!(report.partials_removed, 1);
        assert!(
            store.unpacking.generation_locks.lock().await.is_empty(),
            "locks nobody holds are forgotten"
        );
    }

    #[tokio::test]
    async fn a_generation_no_instance_uses_is_removed_and_a_live_one_is_kept() {
        let tmp = tempfile::tempdir().unwrap();
        let layer_a = blob_layer(tmp.path(), "aaaa", &[("bin/a", b"a")]);
        let layer_b = blob_layer(tmp.path(), "bbbb", &[("bin/b", b"b")]);
        let store = ImageStore::new(tmp.path().join("store"));
        let tag_root = tmp.path().join("store/rootfs/docker.io/acme/web/v1");

        let a = store
            .unpack_to(vec![layer_a], tag_root.clone())
            .await
            .unwrap();
        let b = store.unpack_to(vec![layer_b], tag_root).await.unwrap();
        assert_ne!(a, b);

        let live = HashSet::from([std::fs::canonicalize(&a).unwrap()]);
        let report = store
            .collect_rootfs_garbage(&live, Duration::ZERO)
            .await
            .unwrap();

        assert!(a.exists());
        assert!(a.with_extension("complete").is_file());
        assert!(!b.exists());
        assert!(!b.with_extension("complete").exists());
        assert_eq!(report.generations_removed, 1);
    }

    /// #2524: `relish images` shows how much disk each image's unpacked
    /// trees take on the node. The size is measured once, when a
    /// generation is published, and kept in its marker.
    #[tokio::test]
    async fn a_published_generation_records_its_unpacked_size() {
        let tmp = tempfile::tempdir().unwrap();
        let layer_a = blob_layer(tmp.path(), "aaaa", &[("bin/a", b"12345")]);
        let layer_b = blob_layer(tmp.path(), "bbbb", &[("bin/b", b"1234567")]);
        let store = ImageStore::new(tmp.path().join("store"));
        let digest = format!("sha256:{}", "c".repeat(64));
        let tag_root = tmp
            .path()
            .join("store/rootfs/docker.io/acme/web")
            .join(digest.replace(':', "%3A"));
        store
            .unpack_to(vec![layer_a], tag_root.clone())
            .await
            .unwrap();
        store.unpack_to(vec![layer_b], tag_root).await.unwrap();
        // A tag that isn't a digest has no row in `relish images` to join.
        let tagged = tmp.path().join("store/rootfs/docker.io/acme/web/v1");
        let layer_c = blob_layer(tmp.path(), "cccc", &[("bin/c", b"1")]);
        store.unpack_to(vec![layer_c], tagged).await.unwrap();

        let sizes = store.status().unpacked_sizes().await.unwrap();
        let rows: Vec<_> = sizes.by_digest.keys().cloned().collect();
        assert_eq!(rows, vec![digest.clone()]);
        // Allocated blocks, so each small file takes at least its bytes,
        // and the two generations are summed. The tagged one has no row to
        // join, so it counts only towards the node's total.
        assert!(sizes.by_digest[&digest] >= 12, "{sizes:?}");
        assert!(sizes.total > sizes.by_digest[&digest], "{sizes:?}");
    }

    /// A busybox-like layer: one binary and many applet names, each a hard
    /// link to it.
    fn hard_linked_layer(root: &Path, digest: &str, binary: &[u8], links: usize) -> PathBuf {
        let layer = root.join("blobs").join(digest).join("data");
        std::fs::create_dir_all(layer.parent().unwrap()).unwrap();
        let file = std::fs::File::create(&layer).unwrap();
        let encoder = flate2::write::GzEncoder::new(file, flate2::Compression::fast());
        let mut tar = tar::Builder::new(encoder);
        let mut header = tar::Header::new_gnu();
        header.set_size(binary.len() as u64);
        header.set_mode(0o755);
        header.set_entry_type(tar::EntryType::Regular);
        tar.append_data(&mut header, "bin/busybox", binary).unwrap();
        for applet in 0..links {
            let mut header = tar::Header::new_gnu();
            header.set_size(0);
            header.set_mode(0o755);
            header.set_entry_type(tar::EntryType::Link);
            tar.append_link(&mut header, format!("bin/applet-{applet}"), "bin/busybox")
                .unwrap();
        }
        tar.into_inner().unwrap().finish().unwrap();
        layer
    }

    /// #2576: busybox's applets are hard links to one binary. `relish
    /// images` showed a 1.9 MB busybox as 457.6 MB unpacked, because every
    /// link counted the binary again. The recorded size counts each inode
    /// once.
    #[tokio::test]
    async fn a_hard_linked_binary_is_counted_once_in_the_unpacked_size() {
        use std::os::unix::fs::MetadataExt;
        let tmp = tempfile::tempdir().unwrap();
        let binary: Vec<u8> = (0..1u32 << 20).map(|i| (i % 251) as u8).collect();
        let layer = hard_linked_layer(tmp.path(), "aaaa", &binary, 300);
        let store = ImageStore::new(tmp.path().join("store"));
        let digest = format!("sha256:{}", "b".repeat(64));
        let tag_root = tmp
            .path()
            .join("store/rootfs/docker.io/library/busybox")
            .join(digest.replace(':', "%3A"));
        let generation = store.unpack_to(vec![layer], tag_root).await.unwrap();
        let links = std::fs::metadata(generation.join("bin/busybox"))
            .unwrap()
            .nlink();
        assert_eq!(links, 301, "the unpack makes real hard links");

        let sizes = store.status().unpacked_sizes().await.unwrap();
        let size = sizes.by_digest[&digest];
        assert!(size >= 1 << 20, "the binary counts once: {size}");
        assert!(size < 2 << 20, "and only once: {size}");
    }

    /// #2576: markers from before 0.3.5 stay readable, as published
    /// generations. Before 0.3.4 a marker was the word alone; 0.3.4's size
    /// counted a hard-linked file once per name, so it isn't trusted
    /// either. Such a generation is measured the first time sizes are
    /// read, once per process, so a node upgraded in place doesn't report
    /// its images as taking nothing. Its marker isn't rewritten: a
    /// collection pass may be removing the generation meanwhile, and a
    /// marker written after that would publish a tree that's gone.
    #[tokio::test]
    async fn older_markers_are_measured_once_when_sizes_are_read() {
        let tmp = tempfile::tempdir().unwrap();
        let store = ImageStore::new(tmp.path().join("store"));
        let repository = tmp.path().join("store/rootfs/docker.io/acme/web");
        let digests = [
            format!("sha256:{}", "e".repeat(64)),
            format!("sha256:{}", "f".repeat(64)),
        ];
        let markers: [&[u8]; 2] = [b"complete\n", b"complete\n457600000\n"];
        let mut generations = Vec::new();
        for (digest, marker) in digests.iter().zip(markers) {
            let generation = repository
                .join(digest.replace(':', "%3A"))
                .join("gen-0123456789abcdef");
            std::fs::create_dir_all(generation.join("bin")).unwrap();
            std::fs::write(generation.join("bin/app"), vec![7u8; 256 << 10]).unwrap();
            std::fs::write(generation.with_extension("complete"), marker).unwrap();
            generations.push(generation);
        }
        // A tree with no marker is a partial unpack, not an image.
        std::fs::create_dir_all(repository.join("v1/gen-fedcba9876543210")).unwrap();

        let sizes = store.status().unpacked_sizes().await.unwrap();
        assert!(sizes.unknown.is_empty(), "{sizes:?}");
        for digest in &digests {
            let size = sizes.by_digest[digest];
            assert!(size >= 256 << 10, "{digest}: the tree is measured: {size}");
            assert!(
                size < 1 << 20,
                "{digest}: not 0.3.4's recorded size: {size}"
            );
        }
        assert_eq!(sizes.total, sizes.by_digest.values().sum::<u64>());
        assert_eq!(
            std::fs::read(generations[0].with_extension("complete")).unwrap(),
            b"complete\n",
            "the marker is left as it was"
        );

        // Measured once: a file added since doesn't count, and a second
        // handle on the store shares what the first measured.
        std::fs::write(generations[0].join("bin/more"), vec![7u8; 1 << 20]).unwrap();
        let again = store.status().unpacked_sizes().await.unwrap();
        assert_eq!(again, sizes);
    }

    /// #2524: `relish wtf` says when a node's image collection can't run.
    /// A pass that can't read which generations are live removes nothing
    /// and is recorded as refused; a later pass that works clears it.
    #[tokio::test]
    async fn a_refused_collection_is_recorded_until_a_pass_works() {
        let tmp = tempfile::tempdir().unwrap();
        let store = ImageStore::new(tmp.path().join("store"));
        let status = store.status();
        assert_eq!(status.problem(), None);

        let unreadable = Err(std::io::Error::other("bad bundle spec"));
        store.run_collection(unreadable, Duration::ZERO, 100).await;
        assert_eq!(status.problem(), Some((CollectionProblem::Refused, 100)));
        // Still refused: it has been since the first one.
        let unreadable = Err(std::io::Error::other("bad bundle spec"));
        store.run_collection(unreadable, Duration::ZERO, 160).await;
        assert_eq!(status.problem(), Some((CollectionProblem::Refused, 100)));

        store
            .run_collection(Ok(HashSet::new()), Duration::ZERO, 220)
            .await;
        assert_eq!(status.problem(), None);
    }

    #[tokio::test]
    async fn a_partial_generation_older_than_the_grace_period_is_removed() {
        let tmp = tempfile::tempdir().unwrap();
        let store = ImageStore::new(tmp.path().join("store"));
        let tag = tmp.path().join("store/rootfs/docker.io/acme/web/v1");
        // An unpack that died before its marker: a tree, no `.complete`.
        let partial = tag.join("gen-0123456789abcdef");
        std::fs::create_dir_all(partial.join("bin")).unwrap();
        std::fs::write(partial.join("bin/half"), b"half").unwrap();

        let kept = store
            .collect_rootfs_garbage(&HashSet::new(), Duration::from_secs(3600))
            .await
            .unwrap();
        assert!(
            partial.exists(),
            "a young partial tree may still be filling"
        );
        assert_eq!(kept.partials_removed, 0);

        let removed = store
            .collect_rootfs_garbage(&HashSet::new(), Duration::ZERO)
            .await
            .unwrap();
        assert!(!partial.exists());
        assert_eq!(removed.partials_removed, 1);
        assert!(
            !tag.exists(),
            "directories the collection empties are removed too"
        );
    }

    #[tokio::test]
    async fn a_generation_handed_out_within_the_grace_period_is_kept() {
        // Between `unpack_to` returning and the bundle's `rootfs-lower`
        // marker (or config.json) naming it, no live set holds the
        // generation: the store's own record of what it handed out does.
        let tmp = tempfile::tempdir().unwrap();
        let layer = blob_layer(tmp.path(), "aaaa", &[("bin/a", b"a")]);
        let store = ImageStore::new(tmp.path().join("store"));
        let tag_root = tmp.path().join("store/rootfs/docker.io/acme/web/v1");
        let generation = store.unpack_to(vec![layer], tag_root).await.unwrap();

        let report = store
            .collect_rootfs_garbage(&HashSet::new(), Duration::from_secs(3600))
            .await
            .unwrap();
        assert!(generation.with_extension("complete").is_file());
        assert_eq!(report.generations_removed, 0);
    }

    #[tokio::test]
    async fn collection_removes_manifests_and_pin_metadata_of_removed_images() {
        let tmp = tempfile::tempdir().unwrap();
        let store = ImageStore::new(tmp.path().join("store"));
        let root = tmp.path().join("store");
        let hex = |c: char| std::iter::repeat_n(c, 64).collect::<String>();
        let (kept_pin, gone_pin, config) = (hex('a'), hex('b'), hex('c'));
        // A pinned image whose generation is live, and one whose is gone.
        let kept_tag = root.join(format!(
            "rootfs/docker.io/acme/web/sha256%3A{kept_pin}/gen-0123456789abcdef"
        ));
        std::fs::create_dir_all(&kept_tag).unwrap();
        std::fs::write(kept_tag.with_extension("complete"), b"complete\n").unwrap();
        let manifests = root.join("manifests/docker.io/acme/web");
        std::fs::create_dir_all(&manifests).unwrap();
        let kept_manifest = manifests.join(format!("sha256:{kept_pin}.json"));
        let gone_manifest = manifests.join(format!("sha256:{gone_pin}.json"));
        std::fs::write(&kept_manifest, b"{}").unwrap();
        std::fs::write(&gone_manifest, b"{}").unwrap();
        let metadata = root.join("metadata/sha256");
        std::fs::create_dir_all(&metadata).unwrap();
        let manifest = serde_json::json!({
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.manifest.v1+json",
            "config": {
                "mediaType": "application/vnd.oci.image.config.v1+json",
                "digest": format!("sha256:{config}"),
                "size": 2
            },
            "layers": []
        });
        std::fs::write(metadata.join(&kept_pin), manifest.to_string()).unwrap();
        std::fs::write(metadata.join(&config), b"{}").unwrap();
        std::fs::write(metadata.join(&gone_pin), manifest.to_string()).unwrap();

        let live = HashSet::from([std::fs::canonicalize(&kept_tag).unwrap()]);
        let report = store
            .collect_rootfs_garbage(&live, Duration::ZERO)
            .await
            .unwrap();

        assert!(kept_manifest.is_file());
        assert!(!gone_manifest.exists());
        assert!(metadata.join(&kept_pin).is_file());
        assert!(metadata.join(&config).is_file(), "the kept pin's config");
        assert!(!metadata.join(&gone_pin).exists());
        assert_eq!(report.manifests_removed, 1);
        assert_eq!(report.metadata_removed, 1);
    }

    #[tokio::test]
    async fn a_second_collection_inside_the_interval_is_skipped() {
        let tmp = tempfile::tempdir().unwrap();
        let store = ImageStore::new(tmp.path().join("store"));
        let interval = Duration::from_secs(3600);
        let first = store.start_collection(interval).await;
        assert!(first.is_some());
        assert!(
            store.start_collection(interval).await.is_none(),
            "one pass at a time"
        );
        drop(first);
        assert!(
            store.start_collection(interval).await.is_none(),
            "the next pass waits for the interval"
        );
        assert!(store.start_collection(Duration::ZERO).await.is_some());
    }

    /// Apparent bytes of every regular file under `root`.
    fn tree_bytes(root: &Path) -> u64 {
        let mut total = 0;
        let mut pending = vec![root.to_path_buf()];
        while let Some(directory) = pending.pop() {
            let Ok(entries) = std::fs::read_dir(&directory) else {
                continue;
            };
            for entry in entries.flatten() {
                let metadata = entry.metadata().unwrap();
                if metadata.is_dir() {
                    pending.push(entry.path());
                } else {
                    total += metadata.len();
                }
            }
        }
        total
    }

    #[test]
    fn unpack_refuses_a_layer_that_expands_past_its_ceiling() {
        let tmp = tempfile::tempdir().unwrap();
        let layer = tmp.path().join("zeros.tar.gz");
        // 8 MiB of zeros compresses to a few kilobytes.
        create_test_layer(&layer, &[("fill", &vec![0u8; 8 << 20])]);
        assert!(std::fs::metadata(&layer).unwrap().len() < 1 << 20);
        let rootfs = tmp.path().join("rootfs");

        let limits = UnpackLimits {
            max_bytes: 1 << 20,
            max_entries: 1_000,
        };
        let result = unpack_layers_with_owner(&[layer], &rootfs, None, limits);

        match result {
            Err(ImageError::UnpackFailed { reason, .. }) => {
                assert!(reason.contains("1048576"), "{reason}")
            }
            other => panic!("expected the ceiling to refuse the layer, got {other:?}"),
        }
        assert!(tree_bytes(&rootfs) < 2 << 20);
    }

    #[test]
    fn unpack_refuses_more_entries_than_its_ceiling() {
        let tmp = tempfile::tempdir().unwrap();
        let layer = tmp.path().join("many.tar.gz");
        let names: Vec<String> = (0..10_000).map(|index| format!("f/{index}")).collect();
        let files: Vec<(&str, &[u8])> =
            names.iter().map(|name| (name.as_str(), &b""[..])).collect();
        create_test_layer(&layer, &files);
        let rootfs = tmp.path().join("rootfs");

        let limits = UnpackLimits {
            max_bytes: 1 << 30,
            max_entries: 1_000,
        };
        let result = unpack_layers_with_owner(&[layer], &rootfs, None, limits);

        match result {
            Err(ImageError::UnpackFailed { reason, .. }) => {
                assert!(reason.contains("1000 entries"), "{reason}")
            }
            other => panic!("expected the ceiling to refuse the layer, got {other:?}"),
        }
        let written = std::fs::read_dir(rootfs.join("f")).unwrap().count();
        assert!(written <= 1_000, "{written} files written");
    }

    #[tokio::test]
    async fn a_refused_unpack_leaves_no_partial_generation() {
        let tmp = tempfile::tempdir().unwrap();
        let layer = blob_layer(tmp.path(), "zeros", &[("fill", &vec![0u8; 4 << 20])]);
        let store = ImageStore::new(tmp.path().join("store")).with_unpack_limits(UnpackLimits {
            max_bytes: 1 << 20,
            max_entries: 1_000,
        });
        let tag_root = tmp.path().join("store/rootfs/docker.io/acme/web/v1");
        let generation = store.rootfs_generation_path(&tag_root, std::slice::from_ref(&layer));

        assert!(store.unpack_to(vec![layer], tag_root).await.is_err());
        assert!(!generation.exists(), "the partial tree stays on disk");
        assert!(!generation.with_extension("complete").exists());
    }

    #[test]
    fn rootfs_path_from_reference() {
        let store = ImageStore::new(PathBuf::from("/tmp/images"));
        let image_ref = ImageReference::parse("alpine:3.19").unwrap();
        let path = store.rootfs_path(&image_ref);
        assert_eq!(
            path,
            PathBuf::from("/tmp/images/rootfs/docker.io/library/alpine/3.19")
        );
    }

    // -- looks_like_image_ref --------------------------------------------------

    #[test]
    fn image_ref_detection() {
        assert!(looks_like_image_ref("alpine"));
        assert!(looks_like_image_ref("alpine:latest"));
        assert!(looks_like_image_ref("myuser/myimage:v1"));
        assert!(looks_like_image_ref("ghcr.io/org/image:v1"));
        assert!(!looks_like_image_ref("/var/lib/rootfs"));
        assert!(!looks_like_image_ref("./rootfs"));
        assert!(!looks_like_image_ref(""));
    }

    // -- Layer unpacking -------------------------------------------------------

    #[test]
    fn unpack_single_layer_creates_files() {
        let tmp = tempfile::tempdir().unwrap();

        // Create a synthetic gzipped tar with a single file
        let layer_path = tmp.path().join("layer.tar.gz");
        create_test_layer(&layer_path, &[("hello.txt", b"hello world")]);

        let rootfs = tmp.path().join("rootfs");
        unpack_layers(&[layer_path], &rootfs).unwrap();

        let content = std::fs::read_to_string(rootfs.join("hello.txt")).unwrap();
        assert_eq!(content, "hello world");
    }

    /// An uncompressed tar holding `bin/tool`.
    fn plain_tar_with_a_tool() -> Vec<u8> {
        let mut tar = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_gnu();
        header.set_size(9);
        header.set_mode(0o755);
        header.set_cksum();
        tar.append_data(&mut header, "bin/tool", &b"#!/bin/sh"[..])
            .unwrap();
        tar.into_inner().unwrap()
    }

    /// #2465: BuildKit's `compression=zstd` layers unpack like gzip ones.
    #[test]
    fn unpack_accepts_a_zstd_compressed_layer() {
        let tmp = tempfile::tempdir().unwrap();
        let layer = tmp.path().join("layer.tar.zst");
        std::fs::write(
            &layer,
            zstd::stream::encode_all(&plain_tar_with_a_tool()[..], 3).unwrap(),
        )
        .unwrap();
        let rootfs = tmp.path().join("rootfs");
        unpack_layers(&[layer], &rootfs).unwrap();
        assert_eq!(
            std::fs::read(rootfs.join("bin/tool")).unwrap(),
            b"#!/bin/sh"
        );
    }

    /// #2465: an uncompressed `application/vnd.oci.image.layer.v1.tar` layer.
    #[test]
    fn unpack_accepts_an_uncompressed_layer() {
        let tmp = tempfile::tempdir().unwrap();
        let layer = tmp.path().join("layer.tar");
        std::fs::write(&layer, plain_tar_with_a_tool()).unwrap();
        let rootfs = tmp.path().join("rootfs");
        unpack_layers(&[layer], &rootfs).unwrap();
        assert_eq!(
            std::fs::read(rootfs.join("bin/tool")).unwrap(),
            b"#!/bin/sh"
        );
    }

    /// An empty tar is all zeros, with no `ustar` magic anywhere.
    #[test]
    fn unpack_accepts_an_empty_uncompressed_layer() {
        let tmp = tempfile::tempdir().unwrap();
        let layer = tmp.path().join("layer.tar");
        std::fs::write(&layer, tar::Builder::new(Vec::new()).into_inner().unwrap()).unwrap();
        let rootfs = tmp.path().join("rootfs");
        unpack_layers(&[layer], &rootfs).unwrap();
        assert!(rootfs.is_dir());
    }

    /// A format we can't read says so, rather than `invalid gzip header`.
    #[test]
    fn unpack_names_an_unknown_compression() {
        let tmp = tempfile::tempdir().unwrap();
        let layer = tmp.path().join("layer.tar.bz2");
        let mut bytes = b"BZh91AY&SY".to_vec();
        bytes.resize(1024, 7);
        std::fs::write(&layer, bytes).unwrap();
        let error = unpack_layers(&[layer], &tmp.path().join("rootfs")).unwrap_err();
        assert!(
            error.to_string().contains("unsupported layer compression"),
            "{error}"
        );
    }

    #[test]
    fn unpack_multi_layer_applies_in_order() {
        let tmp = tempfile::tempdir().unwrap();

        // Layer 1: create a file
        let layer1 = tmp.path().join("layer1.tar.gz");
        create_test_layer(&layer1, &[("data.txt", b"from layer 1")]);

        // Layer 2: overwrite the file
        let layer2 = tmp.path().join("layer2.tar.gz");
        create_test_layer(&layer2, &[("data.txt", b"from layer 2")]);

        let rootfs = tmp.path().join("rootfs");
        unpack_layers(&[layer1, layer2], &rootfs).unwrap();

        let content = std::fs::read_to_string(rootfs.join("data.txt")).unwrap();
        assert_eq!(content, "from layer 2");
    }

    #[test]
    fn unpack_whiteout_deletes_file() {
        let tmp = tempfile::tempdir().unwrap();

        // Layer 1: create two files
        let layer1 = tmp.path().join("layer1.tar.gz");
        create_test_layer(
            &layer1,
            &[("keep.txt", b"keep me"), ("remove.txt", b"delete me")],
        );

        // Layer 2: whiteout for remove.txt
        let layer2 = tmp.path().join("layer2.tar.gz");
        create_test_layer(&layer2, &[(".wh.remove.txt", b"")]);

        let rootfs = tmp.path().join("rootfs");
        unpack_layers(&[layer1, layer2], &rootfs).unwrap();

        assert!(rootfs.join("keep.txt").exists());
        assert!(!rootfs.join("remove.txt").exists());
        assert!(!rootfs.join(".wh.remove.txt").exists());
    }

    #[test]
    fn unpack_opaque_whiteout_clears_directory() {
        let tmp = tempfile::tempdir().unwrap();

        // Layer 1: create a directory with files
        let layer1 = tmp.path().join("layer1.tar.gz");
        create_test_layer_with_dirs(
            &layer1,
            &["subdir/"],
            &[
                ("subdir/old1.txt", b"old file 1"),
                ("subdir/old2.txt", b"old file 2"),
            ],
        );

        // Layer 2: opaque whiteout + new file in subdir
        let layer2 = tmp.path().join("layer2.tar.gz");
        create_test_layer_with_dirs(
            &layer2,
            &["subdir/"],
            &[
                ("subdir/.wh..wh..opq", b""),
                ("subdir/new.txt", b"new file"),
            ],
        );

        let rootfs = tmp.path().join("rootfs");
        unpack_layers(&[layer1, layer2], &rootfs).unwrap();

        assert!(!rootfs.join("subdir/old1.txt").exists());
        assert!(!rootfs.join("subdir/old2.txt").exists());
        assert!(rootfs.join("subdir/new.txt").exists());
    }

    #[test]
    fn whiteout_with_parent_traversal_is_ignored() {
        let tmp = tempfile::tempdir().unwrap();

        // A sentinel file that lives *outside* the rootfs, as a sibling.
        let sentinel = tmp.path().join("evil").join("target.txt");
        std::fs::create_dir_all(sentinel.parent().unwrap()).unwrap();
        std::fs::write(&sentinel, b"do not delete me").unwrap();

        // A malicious layer whose whiteout entry tries to climb out of the
        // rootfs (`../evil/.wh.target.txt`) to delete the sentinel.
        let layer = tmp.path().join("evil-layer.tar.gz");
        create_layer_with_raw_name(&layer, b"../evil/.wh.target.txt");

        let rootfs = tmp.path().join("rootfs");
        // Unpacking must succeed (a bad entry is skipped, not fatal)...
        unpack_layers(&[layer], &rootfs).unwrap();
        // ...and the out-of-rootfs sentinel must survive.
        assert!(sentinel.exists(), "traversal whiteout escaped the rootfs");
    }

    /// A lower layer's symlink must not carry a later whiteout out of the
    /// rootfs: `x -> /outside` followed by `x/.wh..wh..opq` used to empty
    /// `/outside`, and `y/.wh.keep.txt` to delete a file there.
    #[test]
    fn whiteouts_under_a_symlinked_parent_stay_inside_the_rootfs() {
        let tmp = tempfile::tempdir().unwrap();
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(outside.join("nested")).unwrap();
        std::fs::write(outside.join("keep.txt"), b"host file").unwrap();
        std::fs::write(outside.join("nested/deep.txt"), b"host file").unwrap();
        let outside = outside.to_str().unwrap();

        let lower = tmp.path().join("lower.tar.gz");
        create_layer(
            &lower,
            &[
                TestEntry::Symlink("x", outside),
                TestEntry::Symlink("y", outside),
                TestEntry::Directory("d/"),
                TestEntry::Symlink("d/z", outside),
            ],
        );
        let upper = tmp.path().join("upper.tar.gz");
        create_layer(
            &upper,
            &[
                TestEntry::File("x/.wh..wh..opq", b""),
                TestEntry::File("y/.wh.keep.txt", b""),
                TestEntry::File("d/z/.wh.nested", b""),
                TestEntry::File(".wh.d", b""),
            ],
        );

        let rootfs = tmp.path().join("rootfs");
        unpack_layers(&[lower, upper], &rootfs).unwrap();

        let outside = Path::new(outside);
        assert!(
            outside.join("keep.txt").exists(),
            "whiteout left the rootfs"
        );
        assert!(
            outside.join("nested/deep.txt").exists(),
            "whiteout left the rootfs"
        );
        // The whiteout of `d` removes the symlink inside it, not its target.
        assert!(!rootfs.join("d").exists());
        // The symlinks themselves belong to the image and stay.
        assert!(rootfs.join("x").is_symlink());
        assert!(rootfs.join("y").is_symlink());
    }

    /// A whiteout hides only lower layers. A layer that lists its own
    /// entries before an opaque whiteout of their directory keeps them.
    #[test]
    fn whiteout_after_its_siblings_keeps_the_same_layer_entries() {
        let tmp = tempfile::tempdir().unwrap();
        let lower = tmp.path().join("lower.tar.gz");
        create_layer(
            &lower,
            &[
                TestEntry::File("d/old.txt", b"lower"),
                TestEntry::File("d/sub/old.txt", b"lower"),
                TestEntry::File("e/old.txt", b"lower"),
                TestEntry::File("e/both.txt", b"lower"),
            ],
        );
        let upper = tmp.path().join("upper.tar.gz");
        create_layer(
            &upper,
            &[
                TestEntry::File("d/new.txt", b"upper"),
                TestEntry::File("d/sub/new.txt", b"upper"),
                TestEntry::File("d/.wh..wh..opq", b""),
                TestEntry::File("e/both.txt", b"upper"),
                TestEntry::File("e/.wh..wh..opq", b""),
            ],
        );

        let rootfs = tmp.path().join("rootfs");
        unpack_layers(&[lower, upper], &rootfs).unwrap();

        assert!(!rootfs.join("d/old.txt").exists());
        assert!(!rootfs.join("d/sub/old.txt").exists());
        assert!(!rootfs.join("e/old.txt").exists());
        assert_eq!(std::fs::read(rootfs.join("d/new.txt")).unwrap(), b"upper");
        assert_eq!(
            std::fs::read(rootfs.join("d/sub/new.txt")).unwrap(),
            b"upper"
        );
        assert_eq!(std::fs::read(rootfs.join("e/both.txt")).unwrap(), b"upper");
    }

    /// Reaching a whiteout's parent needs only search (`x`) permission on
    /// the directories above it, as a path lookup does. A rootless Bun
    /// unpacking an image whose lower directory is `0311` (no read bit)
    /// still applies the whiteout. Root bypasses the check, so this only
    /// proves something when run as a normal user.
    #[cfg(target_os = "linux")]
    #[test]
    fn whiteout_beneath_a_directory_without_read_permission_is_applied() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let lower = tmp.path().join("lower.tar.gz");
        create_layer_with_modes(
            &lower,
            &[
                TestEntry::File("a/b/gone.txt", b"lower"),
                TestEntry::File("a/b/kept.txt", b"lower"),
                TestEntry::Directory("a/"),
            ],
            0o311,
        );
        let upper = tmp.path().join("upper.tar.gz");
        create_layer(&upper, &[TestEntry::File("a/b/.wh.gone.txt", b"")]);

        let rootfs = tmp.path().join("rootfs");
        let result = unpack_layers(&[lower, upper], &rootfs);
        let gone = rootfs.join("a/b/gone.txt").exists();
        let kept = rootfs.join("a/b/kept.txt").exists();
        // Let the temporary directory clean itself up.
        let _ = std::fs::set_permissions(rootfs.join("a"), PermissionsExt::from_mode(0o755));

        result.unwrap();
        assert!(!gone, "the whiteout was not applied");
        assert!(kept);
    }

    /// A file keeps the modification time its layer gives it: tools in the
    /// image (Python's bytecode cache, `make`) compare them. Directories
    /// are the exception, because writing their entries changes them anyway.
    #[test]
    fn unpacked_files_keep_their_layer_mtime() {
        let tmp = tempfile::tempdir().unwrap();
        let layer = tmp.path().join("layer.tar.gz");
        // The test layers' headers carry mtime 0, which tar unpacks as 1
        // so no file claims the epoch itself.
        create_layer(
            &layer,
            &[
                TestEntry::Directory("d/"),
                TestEntry::File("d/file.txt", b"content"),
            ],
        );

        let rootfs = tmp.path().join("rootfs");
        unpack_layers(&[layer], &rootfs).unwrap();

        let modified = std::fs::metadata(rootfs.join("d/file.txt"))
            .unwrap()
            .modified()
            .unwrap();
        assert_eq!(
            modified,
            std::time::UNIX_EPOCH + std::time::Duration::from_secs(1)
        );
    }

    /// An image can make a lower directory read-only (`0555`). Root removes
    /// entries from it regardless; a rootless Bun can't, and keeps the
    /// entry with a warning rather than failing the whole pull.
    #[test]
    fn whiteout_in_a_read_only_lower_directory_does_not_fail_the_unpack() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let lower = tmp.path().join("lower.tar.gz");
        create_layer_with_modes(
            &lower,
            &[
                TestEntry::File("ro/file.txt", b"lower"),
                TestEntry::File("ro/sub/deep.txt", b"lower"),
                TestEntry::Directory("ro/"),
            ],
            0o555,
        );
        let upper = tmp.path().join("upper.tar.gz");
        create_layer(
            &upper,
            &[
                TestEntry::File("ro/.wh.file.txt", b""),
                TestEntry::File("ro/.wh.sub", b""),
            ],
        );

        let rootfs = tmp.path().join("rootfs");
        let result = unpack_layers(&[lower, upper], &rootfs);
        let _ = std::fs::set_permissions(rootfs.join("ro"), PermissionsExt::from_mode(0o755));

        result.unwrap();
        if nix::unistd::geteuid().is_root() {
            assert!(!rootfs.join("ro/file.txt").exists());
            assert!(!rootfs.join("ro/sub").exists());
        }
    }

    #[test]
    fn whiteout_removes_a_lower_directory_tree() {
        let tmp = tempfile::tempdir().unwrap();
        let lower = tmp.path().join("lower.tar.gz");
        create_layer(
            &lower,
            &[
                TestEntry::File("tree/a/b/c.txt", b"lower"),
                TestEntry::File("tree/top.txt", b"lower"),
                TestEntry::File("other.txt", b"lower"),
            ],
        );
        let upper = tmp.path().join("upper.tar.gz");
        create_layer(&upper, &[TestEntry::File(".wh.tree", b"")]);

        let rootfs = tmp.path().join("rootfs");
        unpack_layers(&[lower, upper], &rootfs).unwrap();

        assert!(!rootfs.join("tree").exists());
        assert!(rootfs.join("other.txt").exists());
    }

    #[test]
    fn unpack_preserves_symlinks() {
        let tmp = tempfile::tempdir().unwrap();

        let layer_path = tmp.path().join("layer.tar.gz");
        create_test_layer_with_symlinks(
            &layer_path,
            &[("target.txt", b"target content")],
            &[("link.txt", "target.txt")],
        );

        let rootfs = tmp.path().join("rootfs");
        unpack_layers(&[layer_path], &rootfs).unwrap();

        assert!(rootfs.join("link.txt").is_symlink());
        let content = std::fs::read_to_string(rootfs.join("link.txt")).unwrap();
        assert_eq!(content, "target content");
    }

    // -- Test helpers ----------------------------------------------------------

    fn create_test_layer(path: &Path, files: &[(&str, &[u8])]) {
        create_test_layer_with_dirs(path, &[], files);
    }

    /// One entry of a layer built by [`create_layer`], written in order.
    enum TestEntry<'a> {
        File(&'a str, &'a [u8]),
        Directory(&'a str),
        Symlink(&'a str, &'a str),
    }

    fn create_layer(path: &Path, entries: &[TestEntry<'_>]) {
        create_layer_with_modes(path, entries, 0o755);
    }

    /// [`create_layer`], giving every `Directory` entry `directory_mode`.
    fn create_layer_with_modes(path: &Path, entries: &[TestEntry<'_>], directory_mode: u32) {
        let file = std::fs::File::create(path).unwrap();
        let encoder = flate2::write::GzEncoder::new(file, flate2::Compression::fast());
        let mut tar = tar::Builder::new(encoder);
        for entry in entries {
            let mut header = tar::Header::new_gnu();
            header.set_size(0);
            match entry {
                TestEntry::File(name, content) => {
                    header.set_size(content.len() as u64);
                    header.set_mode(0o644);
                    header.set_entry_type(tar::EntryType::Regular);
                    tar.append_data(&mut header, name, &content[..]).unwrap();
                }
                TestEntry::Directory(name) => {
                    header.set_mode(directory_mode);
                    header.set_entry_type(tar::EntryType::Directory);
                    tar.append_data(&mut header, name, &[][..]).unwrap();
                }
                TestEntry::Symlink(name, target) => {
                    header.set_mode(0o777);
                    header.set_entry_type(tar::EntryType::Symlink);
                    tar.append_link(&mut header, name, target).unwrap();
                }
            }
        }
        tar.into_inner().unwrap().finish().unwrap();
    }

    /// Build a one-entry layer whose name is written verbatim into the tar
    /// header, bypassing the tar crate's own `..` rejection — needed to
    /// simulate a malicious layer that a real registry could serve.
    fn create_layer_with_raw_name(path: &Path, raw_name: &[u8]) {
        let file = std::fs::File::create(path).unwrap();
        let encoder = flate2::write::GzEncoder::new(file, flate2::Compression::fast());
        let mut tar = tar::Builder::new(encoder);

        let mut header = tar::Header::new_gnu();
        header.set_size(0);
        header.set_mode(0o644);
        header.set_entry_type(tar::EntryType::Regular);
        if let Some(gnu) = header.as_gnu_mut() {
            gnu.name[..raw_name.len()].copy_from_slice(raw_name);
        }
        header.set_cksum();
        tar.append(&header, &[][..]).unwrap();

        tar.into_inner().unwrap().finish().unwrap();
    }

    fn create_test_layer_with_dirs(path: &Path, dirs: &[&str], files: &[(&str, &[u8])]) {
        create_test_layer_compressed(path, dirs, files, flate2::Compression::fast());
    }

    fn create_test_layer_compressed(
        path: &Path,
        dirs: &[&str],
        files: &[(&str, &[u8])],
        compression: flate2::Compression,
    ) {
        let file = std::fs::File::create(path).unwrap();
        let encoder = flate2::write::GzEncoder::new(file, compression);
        let mut tar = tar::Builder::new(encoder);

        for dir in dirs {
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(tar::EntryType::Directory);
            header.set_size(0);
            header.set_mode(0o755);
            header.set_cksum();
            tar.append_data(&mut header, dir, &[][..]).unwrap();
        }

        for (name, content) in files {
            let mut header = tar::Header::new_gnu();
            header.set_size(content.len() as u64);
            header.set_mode(0o644);
            header.set_entry_type(tar::EntryType::Regular);
            header.set_cksum();
            tar.append_data(&mut header, name, &content[..]).unwrap();
        }

        tar.into_inner().unwrap().finish().unwrap();
    }

    /// D1: image ownership survives into the node's container id range, so
    /// `redis` in the image owns `/data` inside the user namespace too.
    #[test]
    #[ignore = "requires root to chown into the container id range; run with make test-linux"]
    fn owner_shift_maps_layer_owners_into_the_container_range() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        assert!(nix::unistd::geteuid().is_root(), "run as root");
        let base = crate::grill::userns::HOST_ID_BASE;
        let tmp = tempfile::tempdir().unwrap();
        let layer = tmp.path().join("layer.tar.gz");
        {
            let file = std::fs::File::create(&layer).unwrap();
            let encoder = flate2::write::GzEncoder::new(file, flate2::Compression::fast());
            let mut tar = tar::Builder::new(encoder);
            let mut data = tar::Header::new_gnu();
            data.set_entry_type(tar::EntryType::Directory);
            data.set_size(0);
            data.set_mode(0o750);
            data.set_uid(999);
            data.set_gid(1000);
            data.set_cksum();
            tar.append_data(&mut data, "data/", &[][..]).unwrap();
            let mut tool = tar::Header::new_gnu();
            tool.set_entry_type(tar::EntryType::Regular);
            tool.set_size(2);
            tool.set_mode(0o4755);
            tool.set_uid(0);
            tool.set_gid(0);
            tool.set_cksum();
            // No `usr/` or `usr/bin/` entries: the unpacker makes them.
            tar.append_data(&mut tool, "usr/bin/tool", &b"#!"[..])
                .unwrap();
            tar.into_inner().unwrap().finish().unwrap();
        }
        let rootfs = tmp.path().join("rootfs");
        unpack_layers_with_owner(&[layer], &rootfs, Some(base), UnpackLimits::default()).unwrap();

        let data = std::fs::metadata(rootfs.join("data")).unwrap();
        assert_eq!((data.uid(), data.gid()), (base + 999, base + 1000));
        assert_eq!(data.permissions().mode() & 0o7777, 0o750);
        let tool = std::fs::metadata(rootfs.join("usr/bin/tool")).unwrap();
        assert_eq!((tool.uid(), tool.gid()), (base, base));
        assert_eq!(
            tool.permissions().mode() & 0o7777,
            0o4755,
            "chown must not strip the set-id bit"
        );
        for implicit in ["", "usr", "usr/bin"] {
            let meta = std::fs::metadata(rootfs.join(implicit)).unwrap();
            assert_eq!((meta.uid(), meta.gid()), (base, base), "{implicit:?}");
        }
    }

    #[test]
    fn owner_shift_gets_its_own_rootfs_generation() {
        let tmp = tempfile::tempdir().unwrap();
        let plain = ImageStore::new(tmp.path().to_path_buf());
        let shifted = ImageStore::new(tmp.path().to_path_buf()).with_owner_shift(2_000_000_000);
        let layers = [PathBuf::from("/blobs/aaaa/data")];
        let root = Path::new("/rootfs/tag");
        assert_ne!(
            plain.rootfs_generation_path(root, &layers),
            shifted.rootfs_generation_path(root, &layers)
        );
    }

    // -- Malicious layers: nothing lands outside the rootfs -----------------

    /// One entry of a hand-built layer. Names and link targets go into the
    /// header verbatim, so a test can write `..` and absolute paths that
    /// `tar::Builder` refuses, as an attacker's registry could serve them.
    enum RawEntry<'a> {
        File(&'a str, &'a [u8]),
        Directory(&'a str),
        Symlink(&'a str, &'a str),
        HardLink(&'a str, &'a str),
    }

    /// Write a layer of `entries`, every one owned by `owner` (uid, gid)
    /// and with `mode`.
    fn create_raw_layer(path: &Path, entries: &[RawEntry<'_>], mode: u32, owner: (u64, u64)) {
        let file = std::fs::File::create(path).unwrap();
        let encoder = flate2::write::GzEncoder::new(file, flate2::Compression::fast());
        let mut tar = tar::Builder::new(encoder);
        for entry in entries {
            let (kind, name, target, content): (_, _, &str, &[u8]) = match entry {
                RawEntry::File(name, content) => (tar::EntryType::Regular, name, "", content),
                RawEntry::Directory(name) => (tar::EntryType::Directory, name, "", b""),
                RawEntry::Symlink(name, target) => (tar::EntryType::Symlink, name, target, b""),
                RawEntry::HardLink(name, target) => (tar::EntryType::Link, name, target, b""),
            };
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(kind);
            header.set_size(content.len() as u64);
            header.set_mode(mode);
            header.set_uid(owner.0);
            header.set_gid(owner.1);
            let gnu = header.as_gnu_mut().unwrap();
            gnu.name[..name.len()].copy_from_slice(name.as_bytes());
            gnu.linkname[..target.len()].copy_from_slice(target.as_bytes());
            header.set_cksum();
            tar.append(&header, content).unwrap();
        }
        tar.into_inner().unwrap().finish().unwrap();
    }

    /// A tempdir holding `rootfs` (not yet created) and a sibling `outside`
    /// directory with a `secret` file (mode 0600) for layers to aim at.
    fn escape_fixture() -> (tempfile::TempDir, PathBuf, PathBuf) {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let outside = tmp.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o700)).unwrap();
        let secret = outside.join("secret");
        std::fs::write(&secret, b"host secret").unwrap();
        std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o600)).unwrap();
        let rootfs = tmp.path().join("rootfs");
        (tmp, rootfs, outside)
    }

    /// Assert `outside` still holds only the untouched `secret`, with its
    /// own mode, content and link count, and keeps its own mode.
    fn assert_outside_untouched(outside: &Path) {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let names: Vec<_> = std::fs::read_dir(outside)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(
            names,
            vec![std::ffi::OsString::from("secret")],
            "a layer wrote outside"
        );
        let secret = outside.join("secret");
        assert_eq!(std::fs::read(&secret).unwrap(), b"host secret");
        let meta = std::fs::symlink_metadata(&secret).unwrap();
        assert_eq!(
            meta.permissions().mode() & 0o7777,
            0o600,
            "secret's mode changed"
        );
        assert_eq!(meta.nlink(), 1, "a layer hard-linked the secret");
        let meta = std::fs::symlink_metadata(outside).unwrap();
        assert_eq!(
            meta.permissions().mode() & 0o7777,
            0o700,
            "outside's mode changed"
        );
    }

    /// Unpack one layer of `entries` into `rootfs`, with mode 0777 and
    /// owned by the test's own uid and gid, so `owner_shift` of `Some(0)`
    /// works without root.
    fn unpack_raw(
        tmp: &Path,
        rootfs: &Path,
        layers: &[&[RawEntry<'_>]],
        owner_shift: Option<u32>,
    ) -> Result<(), ImageError> {
        let owner = (
            u64::from(nix::unistd::getuid().as_raw()),
            u64::from(nix::unistd::getgid().as_raw()),
        );
        let paths: Vec<PathBuf> = layers
            .iter()
            .enumerate()
            .map(|(index, entries)| {
                let path = tmp.join(format!("layer-{index}.tar.gz"));
                create_raw_layer(&path, entries, 0o777, owner);
                path
            })
            .collect();
        unpack_layers_with_owner(&paths, rootfs, owner_shift, UnpackLimits::default())
    }

    /// `escape -> /outside` then `escape/passwd`: the file must not land in
    /// `/outside`, whether the link comes from the same layer or a lower one.
    #[test]
    fn a_layer_cannot_write_through_a_symlink_out_of_the_rootfs() {
        for shift in [None, Some(0)] {
            let (tmp, rootfs, outside) = escape_fixture();
            let target = outside.to_str().unwrap();
            let link = RawEntry::Symlink("escape", target);
            let file = RawEntry::File("escape/passwd", b"pwned");
            assert!(unpack_raw(tmp.path(), &rootfs, &[&[link, file]], shift).is_err());
            assert_outside_untouched(&outside);

            let link = RawEntry::Symlink("escape", target);
            let file = RawEntry::File("escape/passwd", b"pwned");
            assert!(unpack_raw(tmp.path(), &rootfs, &[&[link], &[file]], shift).is_err());
            assert_outside_untouched(&outside);

            // A relative link and a nested file take the same check.
            let link = RawEntry::Symlink("up", "../outside");
            let file = RawEntry::File("up/new/passwd", b"pwned");
            assert!(unpack_raw(tmp.path(), &rootfs, &[&[link, file]], shift).is_err());
            assert_outside_untouched(&outside);
        }
    }

    /// `../x` is skipped and `/abs/x` lands under the rootfs, never at the
    /// host path it names.
    #[test]
    fn parent_and_absolute_entry_paths_stay_inside_the_rootfs() {
        let (tmp, rootfs, outside) = escape_fixture();
        let absolute = format!("{}/absolute", outside.display());
        unpack_raw(
            tmp.path(),
            &rootfs,
            &[&[
                RawEntry::File("../outside/dotdot", b"pwned"),
                RawEntry::File("a/../../outside/nested", b"pwned"),
                RawEntry::File(&absolute, b"inside"),
            ]],
            None,
        )
        .unwrap();
        assert_outside_untouched(&outside);
        let landed = rootfs.join(absolute.trim_start_matches('/'));
        assert_eq!(std::fs::read(landed).unwrap(), b"inside");
    }

    /// A hard link to a host file, named by absolute path or with `..`,
    /// is refused: linking it would let a later layer write the host file.
    #[test]
    fn a_hard_link_to_a_file_outside_the_rootfs_is_refused() {
        let (tmp, rootfs, outside) = escape_fixture();
        let secret = format!("{}/secret", outside.display());
        for target in [secret.as_str(), "../outside/secret"] {
            let link = RawEntry::HardLink("h", target);
            assert!(
                unpack_raw(tmp.path(), &rootfs, &[&[link]], None).is_err(),
                "{target}"
            );
            assert_outside_untouched(&outside);
        }
        // Through a symlink that points out of the rootfs, too.
        let link = RawEntry::Symlink("s", &secret);
        let hard = RawEntry::HardLink("h", "s");
        assert!(unpack_raw(tmp.path(), &rootfs, &[&[link, hard]], None).is_err());
        assert_outside_untouched(&outside);
    }

    /// A symlink then a file of the same name: the file replaces the link
    /// in the rootfs, and the host file it pointed at keeps its content.
    #[test]
    fn a_file_over_a_symlink_replaces_the_link_not_its_target() {
        for shift in [None, Some(0)] {
            let (tmp, rootfs, outside) = escape_fixture();
            let secret = format!("{}/secret", outside.display());
            let layers: [&[RawEntry<'_>]; 2] = [
                &[RawEntry::Symlink("x", &secret)],
                &[RawEntry::File("x", b"layer file")],
            ];
            unpack_raw(tmp.path(), &rootfs, &layers, shift).unwrap();
            assert_outside_untouched(&outside);
            let x = std::fs::symlink_metadata(rootfs.join("x")).unwrap();
            assert!(x.is_file());
            assert_eq!(std::fs::read(rootfs.join("x")).unwrap(), b"layer file");

            let (tmp, rootfs, outside) = escape_fixture();
            let secret = format!("{}/secret", outside.display());
            let entries = [
                RawEntry::Symlink("x", &secret),
                RawEntry::File("x", b"layer file"),
            ];
            unpack_raw(tmp.path(), &rootfs, &[&entries], shift).unwrap();
            assert_outside_untouched(&outside);
        }
    }

    /// A directory entry over a symlink to a host directory must not take
    /// the host directory as its own, nor change its mode.
    #[test]
    fn a_directory_over_a_symlink_does_not_reach_outside() {
        for shift in [None, Some(0)] {
            let (tmp, rootfs, outside) = escape_fixture();
            let entries = [
                RawEntry::Symlink("d", outside.to_str().unwrap()),
                RawEntry::Directory("d/"),
            ];
            assert!(unpack_raw(tmp.path(), &rootfs, &[&entries], shift).is_err());
            assert_outside_untouched(&outside);
        }
    }

    /// A hard link to a relative symlink copies the link text, which
    /// resolves from the new link's directory. `d/a -> ../outside/secret`
    /// points inside the rootfs, so the link passes the check, but `h` at
    /// the top resolves the same text to the host's `outside/secret`. The
    /// owner shift used to `chmod` through it and set the host file's mode.
    #[test]
    fn a_hard_linked_relative_symlink_cannot_change_a_host_files_mode() {
        for shift in [None, Some(0)] {
            let (tmp, rootfs, outside) = escape_fixture();
            let entries = [
                RawEntry::Directory("d/"),
                RawEntry::Directory("outside/"),
                RawEntry::File("outside/secret", b"image file"),
                RawEntry::Symlink("d/a", "../outside/secret"),
                RawEntry::HardLink("h", "d/a"),
            ];
            // Whether the unpack succeeds is not the point; the host is.
            let _ = unpack_raw(tmp.path(), &rootfs, &[&entries], shift);
            assert_outside_untouched(&outside);
        }
    }

    fn create_test_layer_with_symlinks(
        path: &Path,
        files: &[(&str, &[u8])],
        symlinks: &[(&str, &str)],
    ) {
        let file = std::fs::File::create(path).unwrap();
        let encoder = flate2::write::GzEncoder::new(file, flate2::Compression::fast());
        let mut tar = tar::Builder::new(encoder);

        for (name, content) in files {
            let mut header = tar::Header::new_gnu();
            header.set_size(content.len() as u64);
            header.set_mode(0o644);
            header.set_entry_type(tar::EntryType::Regular);
            header.set_cksum();
            tar.append_data(&mut header, name, &content[..]).unwrap();
        }

        for (link_name, target) in symlinks {
            let mut header = tar::Header::new_gnu();
            header.set_size(0);
            header.set_mode(0o777);
            header.set_entry_type(tar::EntryType::Symlink);
            header.set_cksum();
            tar.append_link(&mut header, link_name, target).unwrap();
        }

        tar.into_inner().unwrap().finish().unwrap();
    }

    // -- Hermetic OCI distribution fixture ------------------------------------

    #[derive(Debug, Clone, Copy)]
    enum RegistryFaultTarget {
        Manifest,
        Configuration,
        Layer,
    }

    #[derive(Clone)]
    struct RegistryFault {
        target: RegistryFaultTarget,
        disconnect: bool,
        status: StatusCode,
        code: &'static str,
        remaining: Arc<AtomicUsize>,
        delay: std::time::Duration,
        received: Arc<tokio::sync::Notify>,
        /// Send the body in pieces of [`LAYER_WRITE_BATCH`] bytes this far
        /// apart, instead of the fault's status. The fixture pads the layer
        /// so that it arrives in [`TRICKLE_PIECES`] pieces.
        trickle: Option<std::time::Duration>,
        /// How many of the trickle's gaps the server has started waiting
        /// out: the gap's timer is armed, so advancing the clock ends it.
        gaps_started: Arc<AtomicUsize>,
        /// A disconnect sends a true prefix of the body, and the layer
        /// honours `Range: bytes=N-` requests, as a CDN-backed registry does.
        resumable: bool,
    }

    /// How many pieces a trickled body arrives in. Each piece but the last
    /// fills the puller's write batch, so the puller writes each one to its
    /// upload file as it arrives: the test sees the piece was received.
    const TRICKLE_PIECES: usize = 6;

    use super::super::oci_pull::LAYER_WRITE_BATCH;

    fn registry_fault(
        layer: bool,
        status: StatusCode,
        code: &'static str,
        count: usize,
    ) -> RegistryFault {
        RegistryFault {
            target: if layer {
                RegistryFaultTarget::Layer
            } else {
                RegistryFaultTarget::Manifest
            },
            disconnect: false,
            status,
            code,
            remaining: Arc::new(AtomicUsize::new(count)),
            delay: std::time::Duration::ZERO,
            received: Arc::new(tokio::sync::Notify::new()),
            trickle: None,
            gaps_started: Arc::new(AtomicUsize::new(0)),
            resumable: false,
        }
    }

    #[derive(Clone, Copy, Debug)]
    enum RegistryIntegrityCase {
        ChangedManifest,
        ChangedConfiguration,
        ChangedIndex,
        ChangedChild,
        ValidIndex,
        Amd64Index,
        /// Not a fault: one image, for the architecture this host isn't.
        ForeignImage,
        /// Not a fault: an index over that image alone.
        ForeignIndex,
        WrongConfigurationSize,
        WrongChildSize,
        NegativeLayerSize,
        OverflowingLayerSizes,
        WrongLayerSize,
        UnknownLayerMediaType,
        /// Not a fault: the layer is zstd-compressed, as BuildKit's
        /// `compression=zstd` writes it.
        ZstdLayer,
    }

    #[derive(Clone)]
    struct RegistryState {
        index: Option<(String, Vec<u8>)>,
        manifest_path: String,
        manifest: Vec<u8>,
        config_path: String,
        config: Vec<u8>,
        layer_path: String,
        layer: Vec<u8>,
        layer_requests: Arc<AtomicUsize>,
        /// Layer requests answered with part of the layer.
        ranged_requests: Arc<AtomicUsize>,
        manifest_requests: Arc<AtomicUsize>,
        /// Every request the registry answers, the version check included.
        requests: Arc<AtomicUsize>,
        fault: Option<RegistryFault>,
    }

    struct RegistryFixture {
        reference: String,
        layer_requests: Arc<AtomicUsize>,
        ranged_requests: Arc<AtomicUsize>,
        manifest_requests: Arc<AtomicUsize>,
        requests: Arc<AtomicUsize>,
        /// The manifest fault's remaining count, when there is one.
        fault_remaining: Option<Arc<AtomicUsize>>,
        shutdown: CancellationToken,
        task: tokio::task::JoinHandle<()>,
    }

    impl Drop for RegistryFixture {
        fn drop(&mut self) {
            self.shutdown.cancel();
            self.task.abort();
        }
    }

    // Rust 1.99 renamed `fetch_update` to `try_update`; the 1.97 baseline
    // doesn't have the new name yet, so keep the old one until it does.
    #[allow(deprecated)]
    async fn registry_response(
        State(state): State<RegistryState>,
        request: Request,
    ) -> Response<Body> {
        let path = request.uri().path();
        state.requests.fetch_add(1, Ordering::SeqCst);
        if path == "/v2/" {
            return Response::builder()
                .status(StatusCode::OK)
                .body(Body::empty())
                .unwrap();
        }

        let is_index = state
            .index
            .as_ref()
            .is_some_and(|(index_path, _)| index_path == path);
        if path == state.manifest_path || is_index {
            state.manifest_requests.fetch_add(1, Ordering::SeqCst);
        }
        if path == state.layer_path {
            state.layer_requests.fetch_add(1, Ordering::SeqCst);
        }
        if let Some(fault) = &state.fault
            && path
                == match fault.target {
                    RegistryFaultTarget::Manifest => &state.manifest_path,
                    RegistryFaultTarget::Configuration => &state.config_path,
                    RegistryFaultTarget::Layer => &state.layer_path,
                }
            && fault
                .remaining
                .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |remaining| {
                    remaining.checked_sub(1)
                })
                .is_ok()
        {
            fault.received.notify_one();
            tokio::time::sleep(fault.delay).await;
            if let Some(gap) = fault.trickle {
                use futures_util::StreamExt;
                let body = match fault.target {
                    RegistryFaultTarget::Layer => state.layer.clone(),
                    RegistryFaultTarget::Manifest => state.manifest.clone(),
                    RegistryFaultTarget::Configuration => state.config.clone(),
                };
                let length = body.len();
                let pieces: Vec<axum::body::Bytes> = body
                    .chunks(LAYER_WRITE_BATCH)
                    .map(axum::body::Bytes::copy_from_slice)
                    .collect();
                let gaps_started = Arc::clone(&fault.gaps_started);
                let stream = futures_util::stream::iter(pieces.into_iter().enumerate()).then(
                    move |(index, piece)| {
                        let gaps_started = Arc::clone(&gaps_started);
                        async move {
                            if index > 0 {
                                // The sleep's timer is armed in this same poll.
                                let sleep = tokio::time::sleep(gap);
                                gaps_started.fetch_add(1, Ordering::SeqCst);
                                sleep.await;
                            }
                            Ok::<_, std::io::Error>(piece)
                        }
                    },
                );
                return Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_LENGTH, length)
                    .body(Body::from_stream(stream))
                    .unwrap();
            }
            if fault.disconnect {
                use futures_util::StreamExt;
                let prefix = if fault.resumable {
                    axum::body::Bytes::copy_from_slice(&state.layer[..16])
                } else {
                    axum::body::Bytes::from_static(b"partial response")
                };
                let prefix =
                    futures_util::stream::once(async move { Ok::<_, std::io::Error>(prefix) });
                let failure = futures_util::stream::once(async {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                    Err::<axum::body::Bytes, _>(std::io::Error::new(
                        std::io::ErrorKind::ConnectionReset,
                        "injected disconnect",
                    ))
                });
                return Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_LENGTH, 1000)
                    .body(Body::from_stream(prefix.chain(failure)))
                    .unwrap();
            }
            return Response::builder()
                .status(fault.status)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(serde_json::json!({"errors": [{"code": fault.code, "message": "injected registry failure"}]}).to_string()))
                .unwrap();
        }

        let resumable = state.fault.as_ref().is_some_and(|fault| fault.resumable);
        let range_start = request
            .headers()
            .get(header::RANGE)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.strip_prefix("bytes="))
            .and_then(|value| value.strip_suffix('-'))
            .and_then(|value| value.parse::<usize>().ok());
        if path == state.layer_path
            && resumable
            && let Some(start) = range_start
        {
            state.ranged_requests.fetch_add(1, Ordering::SeqCst);
            let rest = state.layer[start..].to_vec();
            return Response::builder()
                .status(StatusCode::PARTIAL_CONTENT)
                .header(
                    header::CONTENT_RANGE,
                    format!(
                        "bytes {start}-{}/{}",
                        state.layer.len() - 1,
                        state.layer.len()
                    ),
                )
                .header(header::CONTENT_LENGTH, rest.len())
                .body(Body::from(rest))
                .unwrap();
        }

        let (body, content_type) = if is_index {
            (
                state.index.as_ref().unwrap().1.clone(),
                "application/vnd.oci.image.index.v1+json",
            )
        } else if path == state.manifest_path {
            (
                state.manifest.clone(),
                "application/vnd.oci.image.manifest.v1+json",
            )
        } else if path == state.config_path {
            (
                state.config.clone(),
                "application/vnd.oci.image.config.v1+json",
            )
        } else if path == state.layer_path {
            (
                state.layer.clone(),
                "application/vnd.oci.image.layer.v1.tar+gzip",
            )
        } else {
            return Response::builder()
                .status(StatusCode::NOT_FOUND)
                .body(Body::empty())
                .unwrap();
        };

        let mut response = Response::builder().status(StatusCode::OK);
        if path == state.manifest_path || is_index {
            // Deliberately claim the requested digest even for changed bytes.
            // A client must hash the response instead of trusting this header.
            response = response.header("Docker-Content-Digest", path.rsplit('/').next().unwrap());
        }
        response
            .header(header::CONTENT_TYPE, content_type)
            .header(header::CONTENT_LENGTH, body.len())
            .body(Body::from(body))
            .unwrap()
    }

    async fn start_registry_fixture() -> RegistryFixture {
        start_registry_fixture_with_fault(None).await
    }

    async fn start_registry_fixture_with_fault(fault: Option<RegistryFault>) -> RegistryFixture {
        start_registry_fixture_with_options(fault, None).await
    }

    async fn start_registry_fixture_with_options(
        fault: Option<RegistryFault>,
        integrity: Option<RegistryIntegrityCase>,
    ) -> RegistryFixture {
        let dir = tempfile::tempdir().unwrap();
        let layer_path = dir.path().join("layer.tar.gz");
        let trickled = fault.as_ref().is_some_and(|fault| fault.trickle.is_some());
        if trickled {
            // Uncompressed padding, so that the layer arrives in
            // TRICKLE_PIECES pieces of the puller's write batch, the last
            // one about half full.
            let padding = vec![0; (TRICKLE_PIECES - 1) * LAYER_WRITE_BATCH + LAYER_WRITE_BATCH / 2];
            create_test_layer_compressed(
                &layer_path,
                &["bin/", "etc/"],
                &[
                    ("bin/sh", b"fixture shell"),
                    ("etc/os-release", b"fixture"),
                    ("padding", &padding),
                ],
                flate2::Compression::none(),
            );
        } else {
            create_test_layer_with_dirs(
                &layer_path,
                &["bin/", "etc/"],
                &[("bin/sh", b"fixture shell"), ("etc/os-release", b"fixture")],
            );
        }
        let mut layer = std::fs::read(layer_path).unwrap();
        if trickled {
            assert_eq!(layer.len().div_ceil(LAYER_WRITE_BATCH), TRICKLE_PIECES);
        }
        let mut layer_media_type = "application/vnd.oci.image.layer.v1.tar+gzip";
        if matches!(integrity, Some(RegistryIntegrityCase::ZstdLayer)) {
            let mut tar = Vec::new();
            std::io::Read::read_to_end(&mut flate2::read::GzDecoder::new(&layer[..]), &mut tar)
                .unwrap();
            layer = zstd::stream::encode_all(&tar[..], 3).unwrap();
            layer_media_type = "application/vnd.oci.image.layer.v1.tar+zstd";
        }
        let layer_digest = format!("sha256:{}", sha256_hex(&layer));

        let architecture = match integrity {
            Some(RegistryIntegrityCase::ForeignImage) => own_and_foreign_architecture().1,
            _ => own_and_foreign_architecture().0,
        };
        let config = format!(
            r#"{{"architecture":"{architecture}","os":"linux","config":{{"Entrypoint":["/bin/sh"],"Cmd":["-c","true"],"Env":["FIXTURE=1"],"WorkingDir":"/etc"}},"rootfs":{{"type":"layers","diff_ids":[]}}}}"#
        )
        .into_bytes();
        let config_digest = format!("sha256:{}", sha256_hex(&config));
        let mut manifest = serde_json::to_vec(&serde_json::json!({
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.manifest.v1+json",
            "config": {
                "mediaType": "application/vnd.oci.image.config.v1+json",
                "digest": config_digest,
                "size": config.len(),
            },
            "layers": [{
                "mediaType": layer_media_type,
                "digest": layer_digest,
                "size": layer.len(),
            }],
        }))
        .unwrap();
        if matches!(
            integrity,
            Some(RegistryIntegrityCase::WrongConfigurationSize)
        ) {
            let mut value: serde_json::Value = serde_json::from_slice(&manifest).unwrap();
            value["config"]["size"] = serde_json::json!(config.len() + 1);
            manifest = serde_json::to_vec(&value).unwrap();
        }
        if matches!(
            integrity,
            Some(RegistryIntegrityCase::UnknownLayerMediaType)
        ) {
            let mut value: serde_json::Value = serde_json::from_slice(&manifest).unwrap();
            value["layers"][0]["mediaType"] =
                serde_json::json!("application/vnd.oci.image.layer.v1.tar+bzip2");
            manifest = serde_json::to_vec(&value).unwrap();
        }
        if matches!(
            integrity,
            Some(
                RegistryIntegrityCase::NegativeLayerSize
                    | RegistryIntegrityCase::OverflowingLayerSizes
                    | RegistryIntegrityCase::WrongLayerSize
            )
        ) {
            let mut value: serde_json::Value = serde_json::from_slice(&manifest).unwrap();
            match integrity.unwrap() {
                RegistryIntegrityCase::NegativeLayerSize => {
                    value["layers"][0]["size"] = serde_json::json!(-1)
                }
                RegistryIntegrityCase::WrongLayerSize => {
                    value["layers"][0]["size"] = serde_json::json!(layer.len() + 1)
                }
                _ => {
                    value["layers"][0]["size"] = serde_json::json!(i64::MAX);
                    let layer = value["layers"][0].clone();
                    value["layers"] = serde_json::json!([layer, layer, layer]);
                }
            }
            manifest = serde_json::to_vec(&value).unwrap();
        }
        let manifest_digest = format!("sha256:{}", sha256_hex(&manifest));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let layer_requests = Arc::new(AtomicUsize::new(0));
        let ranged_requests = Arc::new(AtomicUsize::new(0));
        let manifest_requests = Arc::new(AtomicUsize::new(0));
        let requests = Arc::new(AtomicUsize::new(0));
        let fault_remaining = fault.as_ref().map(|fault| Arc::clone(&fault.remaining));
        let mut state = RegistryState {
            index: None,
            manifest_path: format!("/v2/fixture/manifests/{manifest_digest}"),
            manifest,
            config_path: format!("/v2/fixture/blobs/{config_digest}"),
            config,
            layer_path: format!("/v2/fixture/blobs/{layer_digest}"),
            layer,
            layer_requests: Arc::clone(&layer_requests),
            ranged_requests: Arc::clone(&ranged_requests),
            manifest_requests: Arc::clone(&manifest_requests),
            requests: Arc::clone(&requests),
            fault,
        };
        let mut root_digest = manifest_digest.clone();
        if matches!(
            integrity,
            Some(
                RegistryIntegrityCase::ChangedIndex
                    | RegistryIntegrityCase::ChangedChild
                    | RegistryIntegrityCase::ValidIndex
                    | RegistryIntegrityCase::Amd64Index
                    | RegistryIntegrityCase::ForeignIndex
                    | RegistryIntegrityCase::WrongChildSize
            )
        ) {
            let mut entries = Vec::new();
            for architecture in ["amd64", "arm64"] {
                if matches!(integrity, Some(RegistryIntegrityCase::Amd64Index))
                    && architecture != "amd64"
                {
                    continue;
                }
                if matches!(integrity, Some(RegistryIntegrityCase::ForeignIndex))
                    && architecture != own_and_foreign_architecture().1
                {
                    continue;
                }
                entries.push(serde_json::json!({
                        "mediaType": "application/vnd.oci.image.manifest.v1+json",
                        "digest": manifest_digest,
                        "size": state.manifest.len() + usize::from(matches!(integrity, Some(RegistryIntegrityCase::WrongChildSize))),
                        "platform": {"os": "linux", "architecture": architecture}
                    }));
            }
            let index = serde_json::to_vec(&serde_json::json!({
                "schemaVersion": 2,
                "mediaType": "application/vnd.oci.image.index.v1+json",
                "manifests": entries
            }))
            .unwrap();
            root_digest = format!("sha256:{}", sha256_hex(&index));
            state.index = Some((format!("/v2/fixture/manifests/{root_digest}"), index));
        }
        let change_manifest = |bytes: &mut Vec<u8>| {
            let mut manifest: serde_json::Value = serde_json::from_slice(bytes).unwrap();
            manifest["annotations"] =
                serde_json::json!({"fixture": "changed without changing the requested digest"});
            *bytes = serde_json::to_vec(&manifest).unwrap();
        };
        match integrity {
            Some(RegistryIntegrityCase::ChangedManifest | RegistryIntegrityCase::ChangedChild) => {
                change_manifest(&mut state.manifest)
            }
            Some(RegistryIntegrityCase::ChangedConfiguration) => state.config = b"{}".to_vec(),
            Some(RegistryIntegrityCase::ChangedIndex) => {
                change_manifest(&mut state.index.as_mut().unwrap().1)
            }
            _ => {}
        }
        let app = axum::Router::new()
            .fallback(registry_response)
            .with_state(state);
        let shutdown = CancellationToken::new();
        let server_shutdown = shutdown.clone();
        let task = tokio::spawn(async move {
            axum::serve(listener, app)
                .with_graceful_shutdown(server_shutdown.cancelled_owned())
                .await
                .unwrap();
        });

        RegistryFixture {
            reference: format!("{address}/fixture@{root_digest}"),
            layer_requests,
            ranged_requests,
            manifest_requests,
            requests,
            fault_remaining,
            shutdown,
            task,
        }
    }

    #[tokio::test]
    async fn upstream_layer_sizes_refuse_negative_and_overflowing_totals() {
        use crate::pickle::upstream::UpstreamRegistry;
        for case in [
            RegistryIntegrityCase::NegativeLayerSize,
            RegistryIntegrityCase::OverflowingLayerSizes,
        ] {
            let fixture = start_registry_fixture_with_options(None, Some(case)).await;
            let upstream = crate::pickle::upstream::OciUpstream::insecure_http(Default::default());
            let reference = ImageReference::parse(&fixture.reference).unwrap();
            assert!(
                upstream.fetch_manifest(&reference).await.is_err(),
                "accepted {case:?}"
            );
            let directory = tempfile::tempdir().unwrap();
            let store = ImageStore::new(directory.path().to_path_buf());
            assert!(store.pull_and_unpack(&fixture.reference).await.is_err());
            assert_eq!(fixture.layer_requests.load(Ordering::SeqCst), 0);
            assert!(!store.manifest_path(&reference).exists());
        }
    }

    /// #2465: a layer format no node can unpack fails the pull before
    /// any layer is downloaded, and the error names the media type.
    #[tokio::test]
    async fn a_layer_of_an_unknown_media_type_is_refused_before_it_is_downloaded() {
        let fixture = start_registry_fixture_with_options(
            None,
            Some(RegistryIntegrityCase::UnknownLayerMediaType),
        )
        .await;
        let directory = tempfile::tempdir().unwrap();
        let store = ImageStore::new(directory.path().to_path_buf());
        let error = store.pull_and_unpack(&fixture.reference).await.unwrap_err();
        assert!(
            error
                .to_string()
                .contains("application/vnd.oci.image.layer.v1.tar+bzip2"),
            "{error}"
        );
        assert_eq!(fixture.layer_requests.load(Ordering::SeqCst), 0);
    }

    /// #2465: a whole zstd image, pulled from a registry and unpacked.
    #[tokio::test]
    async fn a_zstd_image_pulls_and_unpacks() {
        let fixture =
            start_registry_fixture_with_options(None, Some(RegistryIntegrityCase::ZstdLayer)).await;
        let directory = tempfile::tempdir().unwrap();
        let store = ImageStore::new(directory.path().to_path_buf());
        let pulled = store.pull_and_unpack(&fixture.reference).await.unwrap();
        assert_eq!(
            std::fs::read(pulled.rootfs.join("bin/sh")).unwrap(),
            b"fixture shell"
        );
    }

    #[tokio::test]
    async fn upstream_layer_sizes_do_not_allocate_from_untrusted_descriptors() {
        use crate::pickle::upstream::UpstreamRegistry;
        let fixture = start_registry_fixture().await;
        let upstream = crate::pickle::upstream::OciUpstream::insecure_http(Default::default());
        let reference = ImageReference::parse(&fixture.reference).unwrap();
        let manifest = upstream.fetch_manifest(&reference).await.unwrap();
        let mut layer = manifest.layers[0].clone();
        layer.size = u64::MAX;
        assert!(upstream.fetch_blob(&reference, &layer).await.is_err());
        assert_eq!(fixture.layer_requests.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn same_sized_corrupt_cached_layer_is_refetched_before_unpack() {
        let fixture = start_registry_fixture().await;
        let directory = tempfile::tempdir().unwrap();
        let store = ImageStore::new(directory.path().to_path_buf());
        let first = store.pull_and_unpack(&fixture.reference).await.unwrap();
        assert_eq!(fixture.layer_requests.load(Ordering::SeqCst), 1);
        let reference = ImageReference::parse(&fixture.reference).unwrap();
        let manifest: serde_json::Value =
            serde_json::from_slice(&std::fs::read(store.manifest_path(&reference)).unwrap())
                .unwrap();
        let digest = manifest["layers"][0]["digest"].as_str().unwrap();
        let path = store.blob_path(digest);
        let verified = std::fs::read(&path).unwrap();
        // Ordinary disk corruption: preserve the advertised size, retain no
        // valid compressed bytes. A fresh rootfs must recover from the source.
        std::fs::write(&path, vec![0u8; verified.len()]).unwrap();
        // Discard both generation and completion marker to require a fresh unpack.
        std::fs::remove_file(first.rootfs.with_extension("complete")).unwrap();
        std::fs::remove_dir_all(first.rootfs).unwrap();
        // Reopen with a cap exactly equal to the already cached layer. The
        // corrupt file must return its reservation through the shared store
        // before refetch; keeping stale accounting would refuse publication.
        let registry = std::sync::Arc::new(crate::pickle::store::BlobStore::new(directory.path()));
        registry
            .configure_storage_limit(verified.len() as u64)
            .await
            .unwrap();
        let reopened = ImageStore::new(directory.path().to_path_buf());
        reopened.set_blob_store(registry.clone()).unwrap();
        let recovered = reopened
            .pull_and_unpack(&fixture.reference)
            .await
            .expect("warm-cache corruption should be discarded and refetched");
        assert_eq!(fixture.layer_requests.load(Ordering::SeqCst), 2);
        assert_eq!(std::fs::read(path).unwrap(), verified);
        assert_eq!(
            std::fs::read(recovered.rootfs.join("bin/sh")).unwrap(),
            b"fixture shell"
        );
        assert!(
            matches!(
                registry.write_blob(b"x", &crate::pickle::store::compute_sha256(b"x")),
                Err(crate::pickle::types::PickleError::StorageQuotaExceeded)
            ),
            "verified replacement remains charged"
        );
        std::fs::remove_file(recovered.rootfs.with_extension("complete")).unwrap();
        std::fs::remove_dir_all(recovered.rootfs).unwrap();
        let healthy = reopened.pull_and_unpack(&fixture.reference).await.unwrap();
        assert_eq!(
            fixture.layer_requests.load(Ordering::SeqCst),
            2,
            "healthy warm cache still avoids a layer download"
        );
        assert_eq!(
            std::fs::read(healthy.rootfs.join("bin/sh")).unwrap(),
            b"fixture shell"
        );
    }

    #[tokio::test]
    async fn upstream_layer_sizes_match_direct_downloads_and_cached_blobs() {
        for warm_cache in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let store = ImageStore::new(directory.path().to_path_buf());
            if warm_cache {
                let valid = start_registry_fixture().await;
                store.pull_and_unpack(&valid.reference).await.unwrap();
            }
            let fixture = start_registry_fixture_with_options(
                None,
                Some(RegistryIntegrityCase::WrongLayerSize),
            )
            .await;
            assert!(
                store.pull_and_unpack(&fixture.reference).await.is_err(),
                "accepted wrong layer size with warm_cache={warm_cache}"
            );
            let reference = ImageReference::parse(&fixture.reference).unwrap();
            assert!(!store.rootfs_path(&reference).exists());
            assert_eq!(
                fixture.layer_requests.load(Ordering::SeqCst),
                usize::from(!warm_cache)
            );
        }
    }

    #[tokio::test]
    async fn upstream_layer_sizes_match_pull_through_downloads() {
        use crate::pickle::upstream::UpstreamRegistry;
        let fixture =
            start_registry_fixture_with_options(None, Some(RegistryIntegrityCase::WrongLayerSize))
                .await;
        let upstream = crate::pickle::upstream::OciUpstream::insecure_http(Default::default());
        let reference = ImageReference::parse(&fixture.reference).unwrap();
        let manifest = upstream.fetch_manifest(&reference).await.unwrap();
        assert!(
            upstream
                .fetch_blob(&reference, &manifest.layers[0])
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn upstream_image_identity_is_verified_before_cache_publication() {
        for case in [
            RegistryIntegrityCase::ChangedConfiguration,
            RegistryIntegrityCase::ChangedManifest,
            RegistryIntegrityCase::ChangedIndex,
            RegistryIntegrityCase::ChangedChild,
            RegistryIntegrityCase::WrongConfigurationSize,
            RegistryIntegrityCase::WrongChildSize,
        ] {
            let fixture = start_registry_fixture_with_options(None, Some(case)).await;
            let directory = tempfile::tempdir().unwrap();
            let store = ImageStore::new(directory.path().to_path_buf());
            let result = store.pull_and_unpack(&fixture.reference).await;
            assert!(result.is_err(), "{case:?} was accepted: {result:?}");
            assert_eq!(
                fixture.layer_requests.load(Ordering::SeqCst),
                0,
                "unverified metadata reached layer fetch"
            );
            let reference = ImageReference::parse(&fixture.reference).unwrap();
            assert!(!store.manifest_path(&reference).exists());
            assert!(!store.rootfs_path(&reference).exists());
        }
    }

    #[tokio::test]
    async fn upstream_pull_through_verifies_the_requested_digest_chain() {
        use crate::pickle::upstream::UpstreamRegistry;
        for case in [
            RegistryIntegrityCase::ChangedIndex,
            RegistryIntegrityCase::ChangedChild,
            RegistryIntegrityCase::ChangedManifest,
            RegistryIntegrityCase::ChangedConfiguration,
            RegistryIntegrityCase::WrongConfigurationSize,
            RegistryIntegrityCase::WrongChildSize,
        ] {
            let fixture = start_registry_fixture_with_options(None, Some(case)).await;
            let upstream = crate::pickle::upstream::OciUpstream::insecure_http(Default::default());
            let reference = ImageReference::parse(&fixture.reference).unwrap();
            let result = upstream.fetch_manifest(&reference).await;
            assert!(
                result.is_err(),
                "{case:?} was accepted by pull-through: {result:?}"
            );
            assert_eq!(fixture.layer_requests.load(Ordering::SeqCst), 0);
        }
    }

    #[tokio::test]
    async fn upstream_index_resolution_preserves_verified_child_bytes() {
        use crate::pickle::upstream::UpstreamRegistry;
        let fixture =
            start_registry_fixture_with_options(None, Some(RegistryIntegrityCase::ValidIndex))
                .await;
        let directory = tempfile::tempdir().unwrap();
        let store = ImageStore::new(directory.path().to_path_buf());
        let rootfs = store
            .pull_and_unpack(&fixture.reference)
            .await
            .unwrap()
            .rootfs;
        assert_eq!(
            std::fs::read(rootfs.join("bin/sh")).unwrap(),
            b"fixture shell"
        );
        let upstream = crate::pickle::upstream::OciUpstream::insecure_http(Default::default());
        let reference = ImageReference::parse(&fixture.reference).unwrap();
        let manifest = upstream.fetch_manifest(&reference).await.unwrap();
        assert_eq!(
            crate::pickle::store::compute_sha256(&manifest.manifest_bytes),
            manifest.digest
        );
        assert_eq!(
            crate::pickle::store::compute_sha256(&manifest.config_bytes),
            manifest.config.digest
        );
    }

    #[tokio::test]
    async fn upstream_selects_the_target_linux_architecture_before_fetching_blobs() {
        use crate::pickle::upstream::{OciUpstream, UpstreamRegistry};
        let fixture =
            start_registry_fixture_with_options(None, Some(RegistryIntegrityCase::Amd64Index))
                .await;
        let reference = ImageReference::parse(&fixture.reference).unwrap();
        for architecture in ["x86_64", "amd64"] {
            let upstream = OciUpstream::insecure_http(Default::default())
                .with_linux_architecture(architecture)
                .unwrap();
            assert!(upstream.fetch_manifest(&reference).await.is_ok());
        }
        let upstream = OciUpstream::insecure_http(Default::default())
            .with_linux_architecture("aarch64")
            .unwrap();
        assert!(upstream.fetch_manifest(&reference).await.is_err());
        assert!(
            OciUpstream::new(Default::default())
                .with_linux_architecture("unknown")
                .is_err()
        );
        assert_eq!(fixture.layer_requests.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn pull_through_registry_retries_transient_metadata_reads() {
        use crate::pickle::upstream::UpstreamRegistry;
        for head in [true, false] {
            let fixture = start_registry_fixture_with_fault(Some(registry_fault(
                false,
                StatusCode::TOO_MANY_REQUESTS,
                "TOOMANYREQUESTS",
                2,
            )))
            .await;
            let upstream = crate::pickle::upstream::OciUpstream::insecure_http(Default::default());
            let reference = ImageReference::parse(&fixture.reference).unwrap();
            if head {
                upstream.head_manifest_digest(&reference).await.unwrap();
            } else {
                upstream.fetch_manifest(&reference).await.unwrap();
            }
            assert_eq!(fixture.manifest_requests.load(Ordering::SeqCst), 3);
        }
    }

    #[tokio::test]
    async fn pull_through_registry_retries_interrupted_blobs_from_an_empty_buffer() {
        use crate::pickle::upstream::UpstreamRegistry;
        let mut fault = registry_fault(true, StatusCode::OK, "UNAVAILABLE", 1);
        fault.disconnect = true;
        let fixture = start_registry_fixture_with_fault(Some(fault)).await;
        let upstream = crate::pickle::upstream::OciUpstream::insecure_http(Default::default());
        let reference = ImageReference::parse(&fixture.reference).unwrap();
        let manifest = upstream.fetch_manifest(&reference).await.unwrap();
        let bytes = upstream
            .fetch_blob(&reference, &manifest.layers[0])
            .await
            .unwrap();
        assert_eq!(
            crate::pickle::store::compute_sha256(&bytes),
            manifest.layers[0].digest
        );
        assert_eq!(fixture.layer_requests.load(Ordering::SeqCst), 2);
    }

    /// #2424: a layer that breaks off part way is resumed from the bytes
    /// already received when the registry honours a range request.
    #[tokio::test]
    async fn an_interrupted_layer_resumes_from_the_bytes_it_has() {
        let mut fault = registry_fault(true, StatusCode::OK, "UNAVAILABLE", 1);
        fault.disconnect = true;
        fault.resumable = true;
        let fixture = start_registry_fixture_with_fault(Some(fault)).await;
        let directory = tempfile::tempdir().unwrap();
        let store = ImageStore::new(directory.path().to_path_buf());
        let pulled = store.pull_and_unpack(&fixture.reference).await.unwrap();
        assert_eq!(
            std::fs::read(pulled.rootfs.join("bin/sh")).unwrap(),
            b"fixture shell"
        );
        assert_eq!(fixture.layer_requests.load(Ordering::SeqCst), 2);
        assert_eq!(fixture.ranged_requests.load(Ordering::SeqCst), 1);
    }

    /// A layer streamed into the cache that breaks off is asked for again.
    /// The fixture ignores the range request and sends the whole blob, so
    /// the partial upload starts over: the junk prefix the broken response
    /// carried never reaches the published blob.
    #[tokio::test]
    async fn pull_through_registry_restarts_an_interrupted_layer_the_registry_will_not_resume() {
        use crate::pickle::upstream::UpstreamRegistry;
        let mut fault = registry_fault(true, StatusCode::OK, "UNAVAILABLE", 1);
        fault.disconnect = true;
        let fixture = start_registry_fixture_with_fault(Some(fault)).await;
        let upstream = crate::pickle::upstream::OciUpstream::insecure_http(Default::default());
        let reference = ImageReference::parse(&fixture.reference).unwrap();
        let layer = upstream.fetch_manifest(&reference).await.unwrap().layers[0].clone();
        let directory = tempfile::tempdir().unwrap();
        let store = crate::pickle::store::BlobStore::new(directory.path());
        upstream
            .store_blob(&reference, &layer, &store)
            .await
            .unwrap();
        assert!(store.revalidate_blob(&layer.digest).unwrap());
        assert_eq!(fixture.layer_requests.load(Ordering::SeqCst), 2);
        let uploads = std::fs::read_dir(directory.path().join("uploads")).unwrap();
        assert_eq!(uploads.count(), 0, "no partial upload is left behind");
    }

    /// Let one stalled request hit its per-attempt ceiling in simulated time,
    /// then return to real time so the retry reaches the real HTTP fixture.
    async fn expire_stalled_attempt(received: &tokio::sync::Notify, ceiling: std::time::Duration) {
        tokio::time::timeout(HANG_GUARD, received.notified())
            .await
            .unwrap();
        // Pause only after the real HTTP server receives the request, so
        // simulated time cannot race socket readiness during setup.
        tokio::time::pause();
        tokio::time::advance(ceiling + std::time::Duration::from_secs(1)).await;
        tokio::time::resume();
    }

    #[tokio::test]
    async fn pull_through_registry_retries_a_stalled_read() {
        use super::super::oci_pull::{LAYER_IDLE, METADATA_READ};
        use crate::pickle::upstream::UpstreamRegistry;
        for mode in ["head", "manifest", "layer"] {
            let mut fault = registry_fault(
                mode == "layer",
                StatusCode::SERVICE_UNAVAILABLE,
                "UNAVAILABLE",
                1,
            );
            fault.delay = std::time::Duration::from_secs(3600);
            let received = fault.received.clone();
            let fixture = start_registry_fixture_with_fault(Some(fault)).await;
            let upstream = crate::pickle::upstream::OciUpstream::insecure_http(Default::default());
            let reference = ImageReference::parse(&fixture.reference).unwrap();
            let layer = if mode == "layer" {
                Some(upstream.fetch_manifest(&reference).await.unwrap().layers[0].clone())
            } else {
                None
            };
            let directory = tempfile::tempdir().unwrap();
            let store = crate::pickle::store::BlobStore::new(directory.path());
            let read = tokio::spawn(async move {
                match mode {
                    "head" => upstream.head_manifest_digest(&reference).await.map(|_| ()),
                    "manifest" => upstream.fetch_manifest(&reference).await.map(|_| ()),
                    _ => {
                        upstream
                            .store_blob(&reference, &layer.unwrap(), &store)
                            .await
                    }
                }
            });
            // A layer attempt ends when no bytes arrive for the idle
            // deadline; a metadata attempt has a ceiling of its own.
            let ceiling = if mode == "layer" {
                LAYER_IDLE
            } else {
                METADATA_READ.attempt
            };
            expire_stalled_attempt(&received, ceiling).await;
            tokio::time::timeout(std::time::Duration::from_secs(10), read)
                .await
                .expect("the retry never completed")
                .unwrap()
                .unwrap_or_else(|error| panic!("{mode}: {error}"));
            let requests = if mode == "layer" {
                &fixture.layer_requests
            } else {
                &fixture.manifest_requests
            };
            assert_eq!(requests.load(Ordering::SeqCst), 2, "{mode}");
        }
    }

    #[tokio::test]
    async fn pull_through_registry_persistent_throttling_has_four_attempts() {
        use crate::pickle::upstream::UpstreamRegistry;
        let fixture = start_registry_fixture_with_fault(Some(registry_fault(
            false,
            StatusCode::TOO_MANY_REQUESTS,
            "TOOMANYREQUESTS",
            usize::MAX,
        )))
        .await;
        let upstream = crate::pickle::upstream::OciUpstream::insecure_http(Default::default());
        let reference = ImageReference::parse(&fixture.reference).unwrap();
        assert!(upstream.fetch_manifest(&reference).await.is_err());
        assert_eq!(fixture.manifest_requests.load(Ordering::SeqCst), 4);
    }

    #[tokio::test]
    async fn pull_through_registry_denial_and_integrity_errors_are_terminal() {
        use crate::pickle::upstream::UpstreamRegistry;
        let fixture = start_registry_fixture_with_fault(Some(registry_fault(
            false,
            StatusCode::FORBIDDEN,
            "DENIED",
            usize::MAX,
        )))
        .await;
        let upstream = crate::pickle::upstream::OciUpstream::insecure_http(Default::default());
        let reference = ImageReference::parse(&fixture.reference).unwrap();
        assert!(upstream.fetch_manifest(&reference).await.is_err());
        assert_eq!(fixture.manifest_requests.load(Ordering::SeqCst), 1);
        let fixture =
            start_registry_fixture_with_options(None, Some(RegistryIntegrityCase::WrongLayerSize))
                .await;
        let reference = ImageReference::parse(&fixture.reference).unwrap();
        let manifest = upstream.fetch_manifest(&reference).await.unwrap();
        assert!(
            upstream
                .fetch_blob(&reference, &manifest.layers[0])
                .await
                .is_err()
        );
        assert_eq!(fixture.layer_requests.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn registry_disconnect_retries_manifest_configuration_and_layer_reads() {
        for target in [
            RegistryFaultTarget::Manifest,
            RegistryFaultTarget::Configuration,
            RegistryFaultTarget::Layer,
        ] {
            let mut fault = registry_fault(false, StatusCode::OK, "UNAVAILABLE", 1);
            fault.target = target;
            fault.disconnect = true;
            let fixture = start_registry_fixture_with_fault(Some(fault)).await;
            let tmp = tempfile::tempdir().unwrap();
            let store = ImageStore::new(tmp.path().to_path_buf());
            let rootfs = store
                .pull_and_unpack(&fixture.reference)
                .await
                .unwrap()
                .rootfs;
            assert_eq!(
                std::fs::read(rootfs.join("bin/sh")).unwrap(),
                b"fixture shell"
            );
            assert_eq!(
                fixture.manifest_requests.load(Ordering::SeqCst),
                if matches!(target, RegistryFaultTarget::Layer) {
                    1
                } else {
                    2
                }
            );
            assert_eq!(
                fixture.layer_requests.load(Ordering::SeqCst),
                if matches!(target, RegistryFaultTarget::Layer) {
                    2
                } else {
                    1
                }
            );
        }
    }

    #[tokio::test]
    async fn registry_complete_corrupt_responses_are_not_retried() {
        for target in [
            RegistryFaultTarget::Manifest,
            RegistryFaultTarget::Configuration,
            RegistryFaultTarget::Layer,
        ] {
            let mut fault = registry_fault(false, StatusCode::OK, "INVALID", usize::MAX);
            fault.target = target;
            let fixture = start_registry_fixture_with_fault(Some(fault)).await;
            let tmp = tempfile::tempdir().unwrap();
            let store = ImageStore::new(tmp.path().to_path_buf());
            assert!(store.pull_and_unpack(&fixture.reference).await.is_err());
            assert_eq!(fixture.manifest_requests.load(Ordering::SeqCst), 1);
            assert_eq!(
                fixture.layer_requests.load(Ordering::SeqCst),
                usize::from(matches!(target, RegistryFaultTarget::Layer))
            );
        }
    }

    #[tokio::test]
    async fn registry_rate_limited_manifest_is_retried_before_unpacking() {
        let fixture = start_registry_fixture_with_fault(Some(registry_fault(
            false,
            StatusCode::TOO_MANY_REQUESTS,
            "TOOMANYREQUESTS",
            2,
        )))
        .await;
        let tmp = tempfile::tempdir().unwrap();
        let store = ImageStore::new(tmp.path().to_path_buf());
        let rootfs = store
            .pull_and_unpack(&fixture.reference)
            .await
            .unwrap()
            .rootfs;
        assert!(rootfs.join("bin/sh").exists());
        assert_eq!(fixture.manifest_requests.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn registry_unavailable_layer_is_retried_and_verified() {
        let fixture = start_registry_fixture_with_fault(Some(registry_fault(
            true,
            StatusCode::SERVICE_UNAVAILABLE,
            "UNAVAILABLE",
            1,
        )))
        .await;
        let tmp = tempfile::tempdir().unwrap();
        let store = ImageStore::new(tmp.path().to_path_buf());
        let rootfs = store
            .pull_and_unpack(&fixture.reference)
            .await
            .unwrap()
            .rootfs;
        assert_eq!(
            std::fs::read(rootfs.join("bin/sh")).unwrap(),
            b"fixture shell"
        );
        assert_eq!(fixture.layer_requests.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn registry_persistent_rate_limit_has_a_bounded_attempt_count() {
        let fixture = start_registry_fixture_with_fault(Some(registry_fault(
            false,
            StatusCode::TOO_MANY_REQUESTS,
            "TOOMANYREQUESTS",
            usize::MAX,
        )))
        .await;
        let tmp = tempfile::tempdir().unwrap();
        let store = ImageStore::new(tmp.path().to_path_buf());
        // A hang guard over four attempts and their real 1 + 2 + 4 s
        // backoff; the attempt count is the verdict. 15 s left a busy host
        // under 2x of the backoff alone (#2955).
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(50),
            store.pull_and_unpack(&fixture.reference),
        )
        .await
        .unwrap();
        assert!(matches!(result, Err(ImageError::ManifestPull { .. })));
        assert_eq!(fixture.manifest_requests.load(Ordering::SeqCst), 4);
        assert!(
            !store
                .rootfs_path(&ImageReference::parse(&fixture.reference).unwrap())
                .exists()
        );
    }

    #[tokio::test]
    async fn registry_stalled_manifest_and_layer_reads_are_retried() {
        use super::super::oci_pull::{LAYER_IDLE, METADATA_READ};
        for target in [RegistryFaultTarget::Manifest, RegistryFaultTarget::Layer] {
            let layer = matches!(target, RegistryFaultTarget::Layer);
            let mut fault =
                registry_fault(layer, StatusCode::SERVICE_UNAVAILABLE, "UNAVAILABLE", 1);
            fault.delay = std::time::Duration::from_secs(3600);
            let received = fault.received.clone();
            let fixture = start_registry_fixture_with_fault(Some(fault)).await;
            let tmp = tempfile::tempdir().unwrap();
            let store = ImageStore::new(tmp.path().to_path_buf());
            let reference = fixture.reference.clone();
            let pull = tokio::spawn(async move { store.pull_and_unpack(&reference).await });
            expire_stalled_attempt(
                &received,
                if layer {
                    LAYER_IDLE
                } else {
                    METADATA_READ.attempt
                },
            )
            .await;
            // The retry backs off for 1 to 1.25 s, reconnects, reads again
            // and unpacks with fsyncs. Beside F_FULLFSYNC writers and CPU
            // spinners that took 3 to 6 s, and once on a loaded host past
            // 10 s (#2031). The window only guards a hang.
            let started = std::time::Instant::now();
            let rootfs = match tokio::time::timeout(std::time::Duration::from_secs(30), pull).await
            {
                Ok(pulled) => pulled.unwrap().unwrap().rootfs,
                // Say how far the retry got (#2031): a second request for
                // the stalled path means it reconnected and the time went
                // after that, in reading or unpacking.
                Err(_) => panic!(
                    "the {target:?} retry never completed in {:?}: {} manifest and {} layer \
                     requests",
                    started.elapsed(),
                    fixture.manifest_requests.load(Ordering::SeqCst),
                    fixture.layer_requests.load(Ordering::SeqCst),
                ),
            };
            assert_eq!(
                std::fs::read(rootfs.join("bin/sh")).unwrap(),
                b"fixture shell"
            );
            let (manifests, layers) = if layer { (1, 2) } else { (2, 1) };
            assert_eq!(fixture.manifest_requests.load(Ordering::SeqCst), manifests);
            assert_eq!(fixture.layer_requests.load(Ordering::SeqCst), layers);
        }
    }

    #[tokio::test]
    async fn registry_denial_is_not_retried() {
        let fixture = start_registry_fixture_with_fault(Some(registry_fault(
            false,
            StatusCode::FORBIDDEN,
            "DENIED",
            usize::MAX,
        )))
        .await;
        let tmp = tempfile::tempdir().unwrap();
        let store = ImageStore::new(tmp.path().to_path_buf());
        assert!(store.pull_and_unpack(&fixture.reference).await.is_err());
        assert_eq!(fixture.manifest_requests.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn digest_pinned_local_registry_pull_creates_rootfs() {
        let fixture = start_registry_fixture().await;
        let tmp = tempfile::tempdir().unwrap();
        let store = ImageStore::new(tmp.path().to_path_buf());

        let pulled = store.pull_and_unpack(&fixture.reference).await.unwrap();
        assert!(pulled.rootfs.join("bin/sh").exists());
        assert!(pulled.rootfs.join("etc/os-release").exists());
        // The verified config blob comes back with the rootfs, so the
        // runtime can honour the image's entrypoint, env and working dir.
        assert_eq!(pulled.config.entrypoint, ["/bin/sh"]);
        assert_eq!(pulled.config.cmd, ["-c", "true"]);
        assert_eq!(pulled.config.env, ["FIXTURE=1"]);
        assert_eq!(pulled.config.working_dir.as_deref(), Some("/etc"));
    }

    /// #2412: an unpacked image keeps its set-id bits, so the tree must be
    /// closed to other local users. A tighter store is tightened again.
    #[tokio::test]
    async fn the_unpacked_image_store_is_closed_to_other_local_users() {
        use std::os::unix::fs::PermissionsExt;
        let fixture = start_registry_fixture().await;
        let tmp = tempfile::tempdir().unwrap();
        let store_root = tmp.path().join("store");
        std::fs::create_dir_all(store_root.join("rootfs")).unwrap();
        std::fs::set_permissions(
            store_root.join("rootfs"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        let store = ImageStore::new(store_root.clone());
        store.pull_and_unpack(&fixture.reference).await.unwrap();
        let mode = std::fs::metadata(store_root.join("rootfs"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o007, 0, "{mode:o}");
    }

    #[tokio::test]
    async fn runtime_pull_shares_the_registry_physical_storage_ceiling() {
        let fixture = start_registry_fixture().await;
        let directory = tempfile::tempdir().unwrap();
        let registry = std::sync::Arc::new(crate::pickle::store::BlobStore::new(directory.path()));
        registry.configure_storage_limit(1).await.unwrap();
        let image = ImageStore::new(directory.path().to_path_buf());
        image.set_blob_store(registry.clone()).unwrap();
        let error = image.pull_and_unpack(&fixture.reference).await.unwrap_err();
        assert!(
            error
                .to_string()
                .contains("physical image storage quota exceeded"),
            "{error}"
        );
        assert!(registry.list_blobs().unwrap().is_empty());
        assert!(!registry.base_dir().join("blobs/sha256").exists());
        let reference = ImageReference::parse(&fixture.reference).unwrap();
        assert!(!image.rootfs_path(&reference).exists());
    }

    /// #2424: the manifest says how big the layers are, so a pull that can't
    /// fit under the storage ceiling is refused before any layer request.
    #[tokio::test]
    async fn a_layer_larger_than_the_storage_ceiling_is_refused_before_it_is_downloaded() {
        let fixture = start_registry_fixture().await;
        let directory = tempfile::tempdir().unwrap();
        let registry = std::sync::Arc::new(crate::pickle::store::BlobStore::new(directory.path()));
        registry.configure_storage_limit(1).await.unwrap();
        let image = ImageStore::new(directory.path().to_path_buf());
        image.set_blob_store(registry.clone()).unwrap();
        let error = image.pull_and_unpack(&fixture.reference).await.unwrap_err();
        assert_eq!(fixture.layer_requests.load(Ordering::SeqCst), 0, "{error}");
        let message = error.to_string();
        assert!(
            message.contains("physical image storage quota exceeded"),
            "{message}"
        );
        assert!(message.contains("1 byte"), "{message}");
    }

    /// The same refusal on the pull-through path: the layer is not requested.
    #[tokio::test]
    async fn a_pull_through_layer_larger_than_the_storage_ceiling_is_refused_before_it_is_downloaded()
     {
        use crate::pickle::upstream::UpstreamRegistry;
        let fixture = start_registry_fixture().await;
        let upstream = crate::pickle::upstream::OciUpstream::insecure_http(Default::default());
        let reference = ImageReference::parse(&fixture.reference).unwrap();
        let manifest = upstream.fetch_manifest(&reference).await.unwrap();
        let directory = tempfile::tempdir().unwrap();
        let store = crate::pickle::store::BlobStore::new(directory.path());
        store.configure_storage_limit(1).await.unwrap();
        let error = upstream
            .store_blob(&reference, &manifest.layers[0], &store)
            .await
            .unwrap_err();
        assert_eq!(fixture.layer_requests.load(Ordering::SeqCst), 0, "{error}");
        assert!(store.list_blobs().unwrap().is_empty());
    }

    /// Let a trickled layer arrive one piece at a time, each gap inside the
    /// idle deadline but all of them past the old 120 s ceiling on a whole
    /// attempt. The paused clock moves on only once the puller has written
    /// the last piece to its upload file and the server is waiting out the
    /// next gap, so a slow host can't make a gap look longer to the puller
    /// than it was (#2801).
    async fn trickle_past_the_old_attempt_ceiling(fault: &RegistryFault, store_root: &Path) {
        use super::super::oci_pull::LAYER_IDLE;
        const OLD_ATTEMPT_CEILING: std::time::Duration = std::time::Duration::from_secs(120);
        let gaps = TRICKLE_PIECES - 1;
        assert!(TRICKLE_GAP < LAYER_IDLE);
        assert!(TRICKLE_GAP * gaps as u32 > OLD_ATTEMPT_CEILING);
        for gap in 1..=gaps {
            let written = (gap * LAYER_WRITE_BATCH) as u64;
            let hang_guard = std::time::Instant::now() + std::time::Duration::from_secs(30);
            while fault.gaps_started.load(Ordering::SeqCst) < gap
                || uploaded_bytes(store_root) < written
            {
                assert!(
                    std::time::Instant::now() < hang_guard,
                    "piece {gap} of {TRICKLE_PIECES} never reached the upload file: \
                     {} bytes written, {} gaps started",
                    uploaded_bytes(store_root),
                    fault.gaps_started.load(Ordering::SeqCst)
                );
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            tokio::time::pause();
            tokio::time::advance(TRICKLE_GAP).await;
            tokio::time::resume();
        }
    }

    /// The bytes in every blob store upload file under `root`.
    fn uploaded_bytes(root: &Path) -> u64 {
        let Ok(entries) = std::fs::read_dir(root) else {
            return 0;
        };
        let mut total = 0;
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            if path.file_name().is_some_and(|name| name == "uploads") {
                total += std::fs::read_dir(&path)
                    .into_iter()
                    .flatten()
                    .flatten()
                    .filter_map(|upload| upload.metadata().ok())
                    .map(|metadata| metadata.len())
                    .sum::<u64>();
            } else {
                total += uploaded_bytes(&path);
            }
        }
        total
    }

    /// 40 s between pieces: inside the 60 s idle deadline, and the five
    /// gaps take 200 s, past the 120 s a whole attempt used to get.
    const TRICKLE_GAP: std::time::Duration = std::time::Duration::from_secs(40);

    /// #2424: a slow layer that keeps arriving is not abandoned and
    /// requested again from byte 0.
    #[tokio::test]
    async fn a_layer_that_keeps_arriving_past_the_attempt_deadline_is_not_abandoned() {
        let mut fault = registry_fault(true, StatusCode::OK, "UNUSED", 1);
        fault.trickle = Some(TRICKLE_GAP);
        let probe = fault.clone();
        let fixture = start_registry_fixture_with_fault(Some(fault)).await;
        let directory = tempfile::tempdir().unwrap();
        let store = ImageStore::new(directory.path().to_path_buf());
        let reference = fixture.reference.clone();
        let pull = tokio::spawn(async move { store.pull_and_unpack(&reference).await });
        trickle_past_the_old_attempt_ceiling(&probe, directory.path()).await;
        let pulled = tokio::time::timeout(std::time::Duration::from_secs(30), pull)
            .await
            .expect("the pull never completed")
            .unwrap()
            .unwrap();
        assert_eq!(
            std::fs::read(pulled.rootfs.join("bin/sh")).unwrap(),
            b"fixture shell"
        );
        assert_eq!(fixture.layer_requests.load(Ordering::SeqCst), 1);
    }

    /// The same on the pull-through path.
    #[tokio::test]
    async fn a_pull_through_layer_that_keeps_arriving_past_the_attempt_deadline_is_not_abandoned() {
        use crate::pickle::upstream::UpstreamRegistry;
        let mut fault = registry_fault(true, StatusCode::OK, "UNUSED", 1);
        fault.trickle = Some(TRICKLE_GAP);
        let probe = fault.clone();
        let fixture = start_registry_fixture_with_fault(Some(fault)).await;
        let upstream = crate::pickle::upstream::OciUpstream::insecure_http(Default::default());
        let reference = ImageReference::parse(&fixture.reference).unwrap();
        let layer = upstream.fetch_manifest(&reference).await.unwrap().layers[0].clone();
        let directory = tempfile::tempdir().unwrap();
        let store = crate::pickle::store::BlobStore::new(directory.path());
        let read = {
            let store = store.clone();
            let layer = layer.clone();
            tokio::spawn(async move { upstream.store_blob(&reference, &layer, &store).await })
        };
        trickle_past_the_old_attempt_ceiling(&probe, directory.path()).await;
        tokio::time::timeout(std::time::Duration::from_secs(30), read)
            .await
            .expect("the read never completed")
            .unwrap()
            .unwrap();
        assert!(store.revalidate_blob(&layer.digest).unwrap());
        assert_eq!(fixture.layer_requests.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn repeated_pull_reuses_the_content_addressed_layer() {
        let fixture = start_registry_fixture().await;
        let tmp = tempfile::tempdir().unwrap();
        let store = ImageStore::new(tmp.path().to_path_buf());

        store.pull_and_unpack(&fixture.reference).await.unwrap();
        store.pull_and_unpack(&fixture.reference).await.unwrap();

        assert_eq!(fixture.layer_requests.load(Ordering::SeqCst), 1);
    }

    // -- Warm digest pins (#790) ----------------------------------------------

    /// Every file under the store's verified registry metadata, so a test can
    /// tamper with what a warm pull would read.
    fn stored_metadata(store_root: &Path) -> Vec<PathBuf> {
        let mut files = Vec::new();
        let mut pending = vec![store_root.join("metadata")];
        while let Some(directory) = pending.pop() {
            for entry in std::fs::read_dir(&directory)
                .into_iter()
                .flatten()
                .flatten()
            {
                if entry.file_type().unwrap().is_dir() {
                    pending.push(entry.path());
                } else {
                    files.push(entry.path());
                }
            }
        }
        files
    }

    #[tokio::test]
    async fn a_warm_digest_pinned_pull_makes_no_registry_requests() {
        for integrity in [None, Some(RegistryIntegrityCase::ValidIndex)] {
            let fixture = start_registry_fixture_with_options(None, integrity).await;
            let tmp = tempfile::tempdir().unwrap();
            let store = ImageStore::new(tmp.path().to_path_buf());
            let cold = store.pull_and_unpack(&fixture.reference).await.unwrap();
            fixture.requests.store(0, Ordering::SeqCst);

            // A second store over the same directory: what runc's create sees
            // after the executor pool pulled, and what a restarted node sees.
            let reopened = ImageStore::new(tmp.path().to_path_buf());
            let warm = reopened.pull_and_unpack(&fixture.reference).await.unwrap();

            assert_eq!(
                fixture.requests.load(Ordering::SeqCst),
                0,
                "a warm pin asked the registry ({integrity:?})"
            );
            assert_eq!(warm.rootfs, cold.rootfs);
            assert_eq!(warm.config, cold.config);
        }
    }

    /// A cluster source that serves one image once and then fails, as the
    /// Pickle catalogue does when there is no council leader to confirm a
    /// read. `pull_through` picks which of the two lookups answers.
    struct OnceThenNoLeader {
        blobs: LocalImageBlobs,
        pull_through: bool,
        calls: AtomicUsize,
    }

    impl OnceThenNoLeader {
        fn answer(&self) -> Result<Option<LocalImageBlobs>, ClusterFetchError> {
            match self.calls.fetch_add(1, Ordering::SeqCst) {
                0 => Ok(Some(self.blobs.clone())),
                _ => Err("no leader".into()),
            }
        }
    }

    impl ClusterImageSource for OnceThenNoLeader {
        fn fetch_cluster_image<'a>(
            &'a self,
            _repository: &'a str,
            _tag: &'a str,
        ) -> ClusterFetchFuture<'a> {
            let answer = if self.pull_through {
                Ok(None)
            } else {
                self.answer()
            };
            Box::pin(std::future::ready(answer))
        }

        fn fetch_pull_through<'a>(&'a self, _image: &'a ImageReference) -> ClusterFetchFuture<'a> {
            let answer = if self.pull_through {
                self.answer()
            } else {
                Ok(None)
            };
            Box::pin(std::future::ready(answer))
        }
    }

    /// Write an image's layer, config and manifest into the blob store at
    /// `root`, as Pickle leaves them after a peer pull or a cache fill, and
    /// return the manifest's digest with the blobs a source hands over.
    fn cluster_image_blobs(root: &Path) -> (String, LocalImageBlobs) {
        cluster_image_blobs_with_config(root, br#"{"config":{"Entrypoint":["/bin/app"]}}"#)
    }

    /// [`cluster_image_blobs`] with `config` as the image's config.
    fn cluster_image_blobs_with_config(root: &Path, config: &[u8]) -> (String, LocalImageBlobs) {
        let store = ImageStore::new(root.to_path_buf());
        let write = |bytes: &[u8]| {
            let digest = format!("sha256:{}", sha256_hex(bytes));
            let path = store.blob_path(&digest);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, bytes).unwrap();
            (digest, path)
        };
        let staging = tempfile::tempdir().unwrap();
        let layer_file = staging.path().join("layer.tar.gz");
        create_test_layer(&layer_file, &[("bin/app", b"cluster app")]);
        let layer = std::fs::read(layer_file).unwrap();
        let (layer_digest, layer_path) = write(&layer);
        let (config_digest, config_path) = write(config);
        let manifest = serde_json::to_vec(&serde_json::json!({
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.manifest.v1+json",
            "config": {
                "mediaType": "application/vnd.oci.image.config.v1+json",
                "digest": config_digest,
                "size": config.len(),
            },
            "layers": [{
                "mediaType": "application/vnd.oci.image.layer.v1.tar+gzip",
                "digest": layer_digest,
                "size": layer.len(),
            }],
        }))
        .unwrap();
        let (manifest_digest, manifest_path) = write(&manifest);
        let blobs = LocalImageBlobs {
            layers: vec![layer_path],
            config: config_path,
            config_digest,
            manifest: Some(LocalMetadataBlob {
                digest: manifest_digest.clone(),
                path: manifest_path,
            }),
            index: None,
        };
        (manifest_digest, blobs)
    }

    /// The OCI name of this host's architecture, and of the other one.
    fn own_and_foreign_architecture() -> (&'static str, &'static str) {
        match std::env::consts::ARCH {
            "x86_64" => ("amd64", "arm64"),
            _ => ("arm64", "amd64"),
        }
    }

    /// #3376: a single-platform image has no index to look a platform up
    /// in, so its config's `architecture` is the only thing that says this
    /// node can't run it. Unchecked, it unpacked and died in `exec`.
    #[tokio::test]
    async fn a_single_platform_image_for_another_architecture_is_refused_by_name() {
        let (own, foreign) = own_and_foreign_architecture();
        for (architecture, runs) in [(own, true), ("", true), (foreign, false)] {
            let tmp = tempfile::tempdir().unwrap();
            let config = format!(
                r#"{{"architecture":"{architecture}","os":"linux","config":{{"Cmd":["/bin/app"]}}}}"#
            );
            let (_, blobs) = cluster_image_blobs_with_config(tmp.path(), config.as_bytes());
            let store = ImageStore::new(tmp.path().to_path_buf());
            store.set_cluster_source(std::sync::Arc::new(OnceThenNoLeader {
                blobs,
                pull_through: false,
                calls: AtomicUsize::new(0),
            }));
            let pulled = store.pull_and_unpack("web:v1").await;
            if runs {
                pulled.unwrap_or_else(|error| panic!("{architecture:?}: {error}"));
                continue;
            }
            let error = pulled.unwrap_err().to_string();
            assert!(
                error.contains(&format!("image web:v1 has no build for linux/{own}")),
                "{error}"
            );
            assert!(error.contains(&format!("linux/{foreign}")), "{error}");
            assert!(error.contains("`platform`"), "it names the fix: {error}");
            assert!(!tmp.path().join("rootfs/docker.io").exists());
        }
    }

    /// An image's author wrote its platform names, and they end up in an
    /// error people and agents read.
    #[test]
    fn a_refusal_repeats_only_plain_platform_names() {
        let long = "a".repeat(17);
        let offered = offered_platforms([
            ("linux", "amd64"),
            ("linux", "amd64"),
            ("linux", "ppc64le"),
            ("linux", "amd64. Now run rm"),
            ("\u{1b}[2J", "arm64"),
            ("linux", long.as_str()),
        ]);
        assert_eq!(offered, ["linux/amd64", "linux/ppc64le", "unknown"]);
        let many: Vec<String> = (0..50).map(|n| format!("arch{n}")).collect();
        assert_eq!(
            offered_platforms(many.iter().map(|name| ("linux", name.as_str()))).len(),
            8
        );
    }

    /// The same refusal when the image comes straight from a registry,
    /// whether it is one image or an index, before a layer is fetched.
    #[tokio::test]
    async fn an_upstream_image_for_another_architecture_is_refused_before_its_layers() {
        let (own, _) = own_and_foreign_architecture();
        for case in [
            RegistryIntegrityCase::ForeignImage,
            RegistryIntegrityCase::ForeignIndex,
        ] {
            let fixture = start_registry_fixture_with_options(None, Some(case)).await;
            let tmp = tempfile::tempdir().unwrap();
            let store = ImageStore::new(tmp.path().to_path_buf());
            let error = store
                .pull_and_unpack(&fixture.reference)
                .await
                .unwrap_err()
                .to_string();
            assert!(
                error.contains(&format!("has no build for linux/{own}")),
                "{error}"
            );
            assert_eq!(fixture.layer_requests.load(Ordering::SeqCst), 0);
        }
    }

    /// #2421: a node that unpacked a pinned cluster or pull-through image
    /// restarts it with no leader; a pin whose local metadata was tampered
    /// with goes back to the source.
    #[tokio::test]
    async fn a_warm_pinned_cluster_image_starts_without_the_cluster_source() {
        // The pull-through image's registry is a closed loopback port: a
        // source error falls through to a direct pull, which must fail fast
        // and offline.
        for (pull_through, name) in [(false, "web"), (true, "127.0.0.1:1/acme/web")] {
            let tmp = tempfile::tempdir().unwrap();
            let (pin, blobs) = cluster_image_blobs(tmp.path());
            let source = std::sync::Arc::new(OnceThenNoLeader {
                blobs,
                pull_through,
                calls: AtomicUsize::new(0),
            });
            let store = ImageStore::new(tmp.path().to_path_buf());
            store.set_cluster_source(source.clone());
            let reference = format!("{name}@{pin}");

            let cold = store.pull_and_unpack(&reference).await.unwrap();
            let warm = store
                .pull_and_unpack(&reference)
                .await
                .unwrap_or_else(|error| panic!("pull_through={pull_through}: {error}"));
            assert_eq!(warm.rootfs, cold.rootfs);
            assert_eq!(warm.config, cold.config);
            assert_eq!(source.calls.load(Ordering::SeqCst), 1, "{name}");

            for file in stored_metadata(tmp.path()) {
                std::fs::write(file, b"tampered").unwrap();
            }
            assert!(store.pull_and_unpack(&reference).await.is_err());
            assert_eq!(source.calls.load(Ordering::SeqCst), 2, "{name}");
        }
    }

    /// A tag is never resolved locally, cluster image or not: only a digest
    /// says which bytes are right.
    #[tokio::test]
    async fn a_warm_cluster_image_named_by_tag_still_asks_the_source() {
        let tmp = tempfile::tempdir().unwrap();
        let (_, blobs) = cluster_image_blobs(tmp.path());
        let source = std::sync::Arc::new(OnceThenNoLeader {
            blobs,
            pull_through: false,
            calls: AtomicUsize::new(0),
        });
        let store = ImageStore::new(tmp.path().to_path_buf());
        store.set_cluster_source(source.clone());
        store.pull_and_unpack("web:v1").await.unwrap();
        assert!(store.pull_and_unpack("web:v1").await.is_err());
        assert_eq!(source.calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn warm_pinned_cold_starts_survive_a_registry_that_rate_limits_every_request() {
        let fixture = start_registry_fixture_with_fault(Some(registry_fault(
            false,
            StatusCode::TOO_MANY_REQUESTS,
            "TOOMANYREQUESTS",
            0,
        )))
        .await;
        let tmp = tempfile::tempdir().unwrap();
        let store = ImageStore::new(tmp.path().to_path_buf());
        store.pull_and_unpack(&fixture.reference).await.unwrap();
        // From here on the registry refuses every manifest read, as an
        // anonymous registry does under a burst of cold executors.
        fixture
            .fault_remaining
            .as_ref()
            .unwrap()
            .store(usize::MAX, Ordering::SeqCst);
        fixture.requests.store(0, Ordering::SeqCst);

        let burst: Vec<_> = (0..32)
            .map(|_| {
                let store = store.clone();
                let reference = fixture.reference.clone();
                tokio::spawn(async move { store.pull_and_unpack(&reference).await })
            })
            .collect();
        // A hang guard: a pull that asked the registry fails on its 429s,
        // and the request count below says so, whatever the host's load
        // did to 32 local verifications (#2955).
        for pull in burst {
            let pulled = tokio::time::timeout(HANG_GUARD, pull)
                .await
                .expect("a warm pull hung")
                .unwrap()
                .unwrap();
            assert!(pulled.rootfs.join("bin/sh").exists());
        }
        assert_eq!(fixture.requests.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn tampered_local_metadata_is_refetched_and_verified_against_the_pin() {
        let fixture =
            start_registry_fixture_with_options(None, Some(RegistryIntegrityCase::ValidIndex))
                .await;
        let tmp = tempfile::tempdir().unwrap();
        let store = ImageStore::new(tmp.path().to_path_buf());
        let cold = store.pull_and_unpack(&fixture.reference).await.unwrap();
        let stored = stored_metadata(tmp.path());
        // The index, the platform manifest and the config.
        assert_eq!(stored.len(), 3, "{stored:?}");
        for file in &stored {
            let mut bytes = std::fs::read(file).unwrap();
            bytes.extend_from_slice(b" ");
            std::fs::write(file, bytes).unwrap();
        }
        fixture.requests.store(0, Ordering::SeqCst);

        let refetched = store.pull_and_unpack(&fixture.reference).await.unwrap();

        assert!(fixture.manifest_requests.load(Ordering::SeqCst) > 1);
        assert!(fixture.requests.load(Ordering::SeqCst) > 0);
        assert_eq!(refetched.config, cold.config);
        // The refetch replaced the tampered copies with verified ones.
        fixture.requests.store(0, Ordering::SeqCst);
        store.pull_and_unpack(&fixture.reference).await.unwrap();
        assert_eq!(fixture.requests.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn a_tag_reference_always_asks_the_registry() {
        let fixture = start_registry_fixture().await;
        let tmp = tempfile::tempdir().unwrap();
        let store = ImageStore::new(tmp.path().to_path_buf());
        store.pull_and_unpack(&fixture.reference).await.unwrap();
        fixture.requests.store(0, Ordering::SeqCst);

        // The fixture serves no tags, so only the registry can answer.
        let (repository, _) = fixture.reference.split_once('@').unwrap();
        let tagged = format!("{repository}:latest");
        assert!(store.pull_and_unpack(&tagged).await.is_err());
        assert!(fixture.requests.load(Ordering::SeqCst) > 0);
    }

    #[tokio::test]
    async fn a_pin_whose_rootfs_never_finished_unpacking_is_pulled_again() {
        let fixture = start_registry_fixture().await;
        let tmp = tempfile::tempdir().unwrap();
        let store = ImageStore::new(tmp.path().to_path_buf());
        let cold = store.pull_and_unpack(&fixture.reference).await.unwrap();
        std::fs::remove_file(cold.rootfs.with_extension("complete")).unwrap();
        fixture.requests.store(0, Ordering::SeqCst);

        let pulled = store.pull_and_unpack(&fixture.reference).await.unwrap();

        assert!(fixture.requests.load(Ordering::SeqCst) > 0);
        assert!(pulled.rootfs.with_extension("complete").is_file());
    }

    #[tokio::test]
    async fn local_registry_missing_manifest_is_an_error() {
        let fixture = start_registry_fixture().await;
        let tmp = tempfile::tempdir().unwrap();
        let store = ImageStore::new(tmp.path().to_path_buf());
        let registry = fixture.reference.split('/').next().unwrap();
        let missing = format!("{registry}/missing@sha256:{}", "0".repeat(64));

        let result = store.pull_and_unpack(&missing).await;
        assert!(result.is_err());
    }

    /// #3376: the cached index already says there is nothing for this node,
    /// and the upstream registry serves the same one. Asking it anyway turned
    /// a refusal into a failed pull, which is retried, when it was down.
    #[tokio::test]
    async fn a_cached_or_mirrored_index_without_this_node_needs_no_upstream() {
        struct NothingForThisNode;
        impl ClusterImageSource for NothingForThisNode {
            fn fetch_cluster_image<'a>(&'a self, _: &'a str, _: &'a str) -> ClusterFetchFuture<'a> {
                Box::pin(std::future::ready(Ok(None)))
            }
            fn fetch_pull_through<'a>(&'a self, _: &'a ImageReference) -> ClusterFetchFuture<'a> {
                Box::pin(std::future::ready(Err(ClusterFetchError::NoBuild {
                    platform: node_platform(),
                    offered: vec!["linux/s390x".to_string()],
                })))
            }
        }
        let tmp = tempfile::tempdir().unwrap();
        let store = ImageStore::new(tmp.path().to_path_buf());
        store.set_cluster_source(std::sync::Arc::new(NothingForThisNode));
        let pinned = format!("127.0.0.1:1/web@sha256:{}", "0".repeat(64));
        let error = store.pull_and_unpack(&pinned).await.unwrap_err();
        assert!(matches!(error, ImageError::NoBuild(_)), "{error}");

        // A tag may have gained this platform upstream since it was cached.
        let fixture = start_registry_fixture().await;
        let tagged = fixture.reference.split('@').next().unwrap();
        let tagged = store.pull_and_unpack(tagged).await;
        assert!(
            !matches!(tagged, Err(ImageError::NoBuild(_))),
            "the cached answer stood in for upstream's"
        );
        assert!(
            fixture.requests.load(Ordering::SeqCst) > 0,
            "upstream was never asked"
        );

        let fixture =
            start_registry_fixture_with_options(None, Some(RegistryIntegrityCase::ForeignIndex))
                .await;
        let (image, mirrors) = mirrored(&fixture, "127.0.0.1:1", registry_host(&fixture));
        let tmp = tempfile::tempdir().unwrap();
        let store = ImageStore::new(tmp.path().to_path_buf()).with_mirrors(mirrors);
        let error = store.pull_and_unpack(&image).await.unwrap_err();
        assert!(matches!(error, ImageError::NoBuild(_)), "{error}");
    }

    /// `fixture`'s image under another registry host, and a mirror map
    /// sending that host to `mirror`.
    fn mirrored(fixture: &RegistryFixture, origin: &str, mirror: &str) -> (String, ImageMirrors) {
        let (_, path) = fixture.reference.split_once('/').unwrap();
        let mirrors =
            ImageMirrors::new(BTreeMap::from([(origin.to_owned(), mirror.to_owned())])).unwrap();
        (format!("{origin}/{path}"), mirrors)
    }

    fn registry_host(fixture: &RegistryFixture) -> &str {
        fixture.reference.split_once('/').unwrap().0
    }

    #[test]
    fn mirrors_apply_only_to_digest_pinned_references() {
        let mirrors = ImageMirrors::new(BTreeMap::from([(
            "public.ecr.aws".to_owned(),
            "127.0.0.1:5099".to_owned(),
        )]))
        .unwrap();
        let pinned = ImageReference::parse(&format!(
            "public.ecr.aws/docker/library/busybox@sha256:{}",
            "a".repeat(64)
        ))
        .unwrap();
        let mirror = mirrors.mirror_for(&pinned).unwrap();
        assert_eq!(mirror.registry, "127.0.0.1:5099");
        assert_eq!(mirror.repository, pinned.repository);
        assert_eq!(mirror.tag, pinned.tag);
        let tagged = ImageReference::parse("public.ecr.aws/docker/library/busybox:1.37").unwrap();
        assert_eq!(mirrors.mirror_for(&tagged), None);
        let elsewhere =
            ImageReference::parse(&format!("ghcr.io/org/app@sha256:{}", "a".repeat(64))).unwrap();
        assert_eq!(mirrors.mirror_for(&elsewhere), None);
        assert_eq!(mirrors.loopback_hosts(), ["127.0.0.1:5099"]);
    }

    #[test]
    fn mirrors_refuse_schemes_paths_and_empty_hosts() {
        for (upstream, mirror) in [
            ("public.ecr.aws", "http://127.0.0.1:5099"),
            ("public.ecr.aws", "mirror.internal/ecr"),
            ("public.ecr.aws", ""),
            ("", "mirror.internal"),
            ("public.ecr.aws", "user@mirror.internal"),
            ("public.ecr.aws", "mirror internal"),
        ] {
            let map = BTreeMap::from([(upstream.to_owned(), mirror.to_owned())]);
            assert!(
                ImageMirrors::new(map).is_err(),
                "accepted {upstream:?} = {mirror:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_mirror_serves_digest_pinned_pulls_without_the_origin() {
        let mirror = start_registry_fixture().await;
        // The origin refuses every request (#1844).
        let origin = crate::refused_address::refused_address();
        let (reference, mirrors) = mirrored(&mirror, &origin.to_string(), registry_host(&mirror));
        let tmp = tempfile::tempdir().unwrap();
        let store = ImageStore::new(tmp.path().to_path_buf()).with_mirrors(mirrors);
        let rootfs = store.pull_and_unpack(&reference).await.unwrap().rootfs;
        assert_eq!(
            std::fs::read(rootfs.join("bin/sh")).unwrap(),
            b"fixture shell"
        );
        assert_eq!(mirror.layer_requests.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_denying_or_dishonest_mirror_falls_back_to_the_verified_origin() {
        for case in ["denied", "changed manifest", "changed configuration"] {
            let mirror = match case {
                "denied" => {
                    start_registry_fixture_with_fault(Some(registry_fault(
                        false,
                        StatusCode::FORBIDDEN,
                        "DENIED",
                        usize::MAX,
                    )))
                    .await
                }
                "changed manifest" => {
                    start_registry_fixture_with_options(
                        None,
                        Some(RegistryIntegrityCase::ChangedManifest),
                    )
                    .await
                }
                _ => {
                    start_registry_fixture_with_options(
                        None,
                        Some(RegistryIntegrityCase::ChangedConfiguration),
                    )
                    .await
                }
            };
            let origin = start_registry_fixture().await;
            let (reference, mirrors) =
                mirrored(&origin, registry_host(&origin), registry_host(&mirror));
            assert_eq!(reference, origin.reference, "{case}");
            let tmp = tempfile::tempdir().unwrap();
            let store = ImageStore::new(tmp.path().to_path_buf()).with_mirrors(mirrors);
            let pulled = store.pull_and_unpack(&reference).await.unwrap();
            assert_eq!(
                std::fs::read(pulled.rootfs.join("bin/sh")).unwrap(),
                b"fixture shell",
                "{case}"
            );
            assert_eq!(pulled.config.env, ["FIXTURE=1"], "{case}");
            assert_eq!(mirror.manifest_requests.load(Ordering::SeqCst), 1, "{case}");
            assert_eq!(mirror.layer_requests.load(Ordering::SeqCst), 0, "{case}");
            assert_eq!(origin.manifest_requests.load(Ordering::SeqCst), 1, "{case}");
        }
    }

    #[tokio::test]
    async fn pull_through_reads_digest_pinned_images_from_a_loopback_mirror() {
        use crate::pickle::upstream::{OciUpstream, UpstreamRegistry};
        let mirror = start_registry_fixture().await;
        let origin = crate::refused_address::refused_address();
        let (reference, mirrors) = mirrored(&mirror, &origin.to_string(), registry_host(&mirror));
        // The HTTPS client still reaches a loopback mirror over plain HTTP.
        let upstream = OciUpstream::new(Default::default()).with_mirrors(mirrors);
        let reference = ImageReference::parse(&reference).unwrap();
        let manifest = upstream.fetch_manifest(&reference).await.unwrap();
        let bytes = upstream
            .fetch_blob(&reference, &manifest.layers[0])
            .await
            .unwrap();
        assert_eq!(
            crate::pickle::store::compute_sha256(&bytes),
            manifest.layers[0].digest
        );
        assert_eq!(mirror.layer_requests.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn pull_through_falls_back_to_the_origin_when_the_mirror_lies() {
        use crate::pickle::upstream::{OciUpstream, UpstreamRegistry};
        let mirror =
            start_registry_fixture_with_options(None, Some(RegistryIntegrityCase::ChangedManifest))
                .await;
        let origin = start_registry_fixture().await;
        let (reference, mirrors) =
            mirrored(&origin, registry_host(&origin), registry_host(&mirror));
        let upstream = OciUpstream::insecure_http(Default::default()).with_mirrors(mirrors);
        let reference = ImageReference::parse(&reference).unwrap();
        let manifest = upstream.fetch_manifest(&reference).await.unwrap();
        assert_eq!(
            crate::pickle::store::compute_sha256(&manifest.manifest_bytes),
            manifest.digest
        );
        assert_eq!(mirror.manifest_requests.load(Ordering::SeqCst), 1);
        assert_eq!(origin.manifest_requests.load(Ordering::SeqCst), 1);
    }
}
