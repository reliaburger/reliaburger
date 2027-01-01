//! Build job execution — in-cluster image building via buildah.
//!
//! The build flow:
//! 1. CLI tars the build context and uploads it to Pickle as a blob
//! 2. Build job is scheduled to a node (like any other job)
//! 3. Target node downloads the context blob from Pickle, extracts it
//! 4. Buildah builds the image and pushes it back to Pickle
//!
//! This design means the build context doesn't need to be on a shared
//! filesystem — Pickle (which every node already talks to) handles
//! the transfer.

use std::path::{Component, Path, PathBuf};

use crate::config::build::{BuildSpec, PickleDestination, parse_pickle_destination};
use crate::config::error::ConfigError;

/// Ceiling on the number of entries a context archive may contain.
/// Generous for any real build context; small enough that an
/// entry-bomb archive cannot exhaust inodes or directory entries.
pub const MAX_CONTEXT_ENTRIES: usize = 65_536;

/// The scratch repository `relish build` uploads its context tarball to.
/// It only ever holds bare blobs: nothing tags or publishes a manifest here.
pub const BUILD_CONTEXT_REPOSITORY: &str = "_buildcontext";

/// Default Pickle registry port.
///
/// X1 regression note: this used to be 9117 — the *Bun API* port,
/// which has no `/v2` routes — so context uploads always 404ed.
/// It must match `ImagesSection::default().registry_port`.
const DEFAULT_PICKLE_PORT: u16 = 5050;

/// A prepared buildah build, ready for execution as a process job.
///
/// Contains the `buildah bud` command the build node runs as a subprocess,
/// and what it needs to export and upload the result afterwards.
#[derive(Debug, Clone)]
pub struct BuildahJob {
    /// The buildah bud command and arguments.
    pub build_cmd: Vec<String>,
    /// Destination image reference.
    pub destination: PickleDestination,
    /// Local image tag (used between build and push).
    pub local_tag: String,
    /// Digest of the context blob in Pickle (for the build node to download).
    pub context_blob_digest: String,
    /// The platforms the build targets, as the spec lists them. More than one
    /// means `local_tag` names a Buildah manifest list, not an image.
    pub platforms: Vec<String>,
}

impl BuildahJob {
    /// Whether the build produces a manifest list (one image per platform).
    pub fn is_multi_platform(&self) -> bool {
        self.platforms.len() > 1
    }
}

/// Where Buildah keeps its images and containers on a build node.
///
/// Builds used the host default (`/var/lib/containers/storage`), which other
/// tools on the host (an operator's podman) share. The runner prunes this
/// storage after every build, so it must own it outright: pruning a shared
/// root could delete someone else's images.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildahStorage {
    /// Buildah's `--root`: images, layers and containers.
    pub root: PathBuf,
    /// Buildah's `--runroot`: locks and other transient state.
    pub runroot: PathBuf,
}

impl BuildahStorage {
    /// Storage under `base`: `base/root` and `base/run`.
    pub fn under(base: &Path) -> Self {
        Self {
            root: base.join("root"),
            runroot: base.join("run"),
        }
    }
}

/// Prefix a `buildah …` command with the storage flags, so it acts on the
/// node's own Buildah storage. Global flags go straight after the program
/// name, before the subcommand.
pub fn with_buildah_storage(cmd: &[String], storage: &BuildahStorage) -> Vec<String> {
    let Some((program, rest)) = cmd.split_first() else {
        return Vec::new();
    };
    let mut args = vec![
        program.clone(),
        "--root".to_string(),
        storage.root.to_string_lossy().into_owned(),
        "--runroot".to_string(),
        storage.runroot.to_string_lossy().into_owned(),
    ];
    args.extend(rest.iter().cloned());
    args
}

/// Result of a build job.
#[derive(Debug, Clone)]
pub struct BuildResult {
    /// The destination where the image was pushed.
    pub destination: PickleDestination,
    /// Number of layers produced.
    pub layers: usize,
    /// Total image size in bytes.
    pub size_bytes: u64,
}

/// Errors from build job execution.
#[derive(Debug, thiserror::Error)]
pub enum BuildError {
    #[error("build context {path:?} does not exist or isn't a directory")]
    ContextNotFound { path: PathBuf },

    #[error("dockerfile {path:?} not found in context")]
    DockerfileNotFound { path: String },

    #[error("destination validation failed: {0}")]
    InvalidDestination(ConfigError),

    #[error("destination pushes to namespace {namespace:?}, which does not exist")]
    UnknownNamespace { namespace: String },

    #[error("failed to tar build context: {reason}")]
    TarFailed { reason: String },

    #[error("builder failed: {reason}")]
    BuilderFailed { reason: String },

    #[error("push to pickle failed: {reason}")]
    PushFailed { reason: String },

    #[error("dockerfile path {path:?} escapes the build context")]
    DockerfileOutsideContext { path: String },

    #[error("build context exceeds the {limit_bytes} byte limit")]
    ContextTooLarge { limit_bytes: u64 },

    #[error("build context entry {path:?} rejected: {reason}")]
    UnsafeContextEntry { path: String, reason: String },

    #[error("build context has more than {limit} entries")]
    ContextTooManyEntries { limit: usize },

    #[error("exported image lacks requested platform(s) {missing:?}; it has {exported:?}")]
    MissingPlatforms {
        missing: Vec<String>,
        exported: Vec<String>,
    },

    #[error("i/o error: {0}")]
    Io(std::io::Error),
}

crate::error_chain::cause_from!(
    BuildError::InvalidDestination(ConfigError),
    BuildError::Io(std::io::Error),
);

/// Validate what a node uses of a build spec: the destination and the
/// Dockerfile's path inside the context.
///
/// `spec.context` is a path on the client's disk. A node builds from the
/// uploaded archive, so it mustn't look for that path on its own (#3439);
/// the client checks it with [`check_context`].
pub fn validate_build(spec: &BuildSpec) -> Result<PickleDestination, BuildError> {
    let dest = parse_pickle_destination(&spec.destination)?;
    validate_dockerfile_path(&spec.dockerfile)?;
    Ok(dest)
}

/// Check that `context_dir`, on this machine, is a directory that holds
/// `dockerfile`. The client calls this before it uploads the context.
pub fn check_context(context_dir: &Path, dockerfile: &str) -> Result<(), BuildError> {
    if !context_dir.is_dir() {
        return Err(BuildError::ContextNotFound {
            path: context_dir.to_path_buf(),
        });
    }
    if !context_dir.join(dockerfile).is_file() {
        return Err(BuildError::DockerfileNotFound {
            path: dockerfile.to_string(),
        });
    }
    Ok(())
}

/// Tar a build context directory into bytes.
///
/// Creates a tar archive of the context directory. The Dockerfile and
/// all source files are included. The archive is what gets uploaded
/// to Pickle as a blob and downloaded by the build node.
pub fn tar_context(context_dir: &Path) -> Result<Vec<u8>, BuildError> {
    if !context_dir.exists() {
        return Err(BuildError::ContextNotFound {
            path: context_dir.to_path_buf(),
        });
    }

    let mut archive = Vec::new();
    {
        let mut tar = tar::Builder::new(&mut archive);
        tar.append_dir_all(".", context_dir)
            .map_err(|e| BuildError::TarFailed {
                reason: format!("failed to add {}: {e}", context_dir.display()),
            })?;
        tar.finish().map_err(|e| BuildError::TarFailed {
            reason: format!("failed to finalise tar: {e}"),
        })?;
    }
    Ok(archive)
}

/// Compute the SHA-256 digest of data, in the format Pickle expects.
pub fn digest_of(data: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let hash = Sha256::digest(data);
    format!("sha256:{}", hex::encode(hash))
}

/// Prepare a buildah build job from a BuildSpec.
///
/// The `context_digest` is the Pickle blob digest of the tarred build
/// context (uploaded by the CLI before scheduling the job). The build
/// node downloads this blob, extracts it, and runs buildah.
///
/// There is no push command: a `docker://` push can't present the service
/// token Pickle requires (B1), so the runner exports an OCI layout with
/// [`buildah_export_to_oci_args`] and uploads it itself.
pub fn execute_build(
    spec: &BuildSpec,
    context_digest: &str,
    pickle_port: Option<u16>,
) -> Result<BuildahJob, BuildError> {
    let dest = validate_build(spec)?;
    let port = pickle_port.unwrap_or(DEFAULT_PICKLE_PORT);

    let local_tag = format!("localhost:{port}/{}:{}", dest.name, dest.tag);
    let build_cmd = buildah_build_args(spec, &local_tag);

    Ok(BuildahJob {
        build_cmd,
        destination: dest,
        local_tag,
        context_blob_digest: context_digest.to_string(),
        platforms: spec.platform.clone(),
    })
}

/// Generate the `buildah bud` command arguments.
///
/// The context path is `/tmp/reliaburger-build/{digest}/` — the build
/// node extracts the context blob there before running buildah.
fn buildah_build_args(spec: &BuildSpec, local_tag: &str) -> Vec<String> {
    let mut args = vec![
        "buildah".to_string(),
        "bud".to_string(),
        "--storage-driver".to_string(),
        "vfs".to_string(),
        "-f".to_string(),
        spec.dockerfile.clone(),
    ];

    // Platform targeting: single platform uses -t, multiple uses --manifest
    if spec.platform.len() > 1 {
        args.push("--platform".to_string());
        args.push(spec.platform.join(","));
        args.push("--manifest".to_string());
        args.push(local_tag.to_string());
    } else {
        if let Some(platform) = spec.platform.first() {
            args.push("--platform".to_string());
            args.push(platform.clone());
        }
        args.push("-t".to_string());
        args.push(local_tag.to_string());
    }

    for (key, value) in &spec.args {
        args.push("--build-arg".to_string());
        args.push(format!("{key}={value}"));
    }

    // Context directory — the extracted blob on the build node
    args.push(".".to_string());

    args
}

/// Generate a `buildah push` that exports the built image to a *local* OCI
/// image layout directory (`oci:{dir}:{tag}`) instead of pushing to a
/// `docker://` registry (B1).
///
/// Pickle authorises the runner's registry writes with the internal service
/// token. `buildah push` can only offer it through `--creds` (HTTP Basic),
/// which Pickle refuses on a plaintext listener and which would put the
/// service token on buildah's command line, readable by anything that can list
/// processes. So the clustered runner uses this command to write a local
/// layout, then uploads it through the registry client that carries the token
/// as a bearer header. A local layout export needs no TLS and no credentials.
///
/// A multi-platform build leaves a manifest list under `local_tag`, and
/// `buildah push` of a list exports only the builder's own platform. So a
/// multi-platform job exports with `buildah manifest push --all`, which writes
/// the index and every platform's image into the layout.
pub fn buildah_export_to_oci_args(job: &BuildahJob, oci_layout_dir: &Path) -> Vec<String> {
    let destination = format!(
        "oci:{}:{}",
        oci_layout_dir.to_string_lossy(),
        job.destination.tag
    );
    let mut args = vec![
        "buildah".to_string(),
        "--storage-driver".to_string(),
        "vfs".to_string(),
    ];
    if job.is_multi_platform() {
        args.extend([
            "manifest".to_string(),
            "push".to_string(),
            "--all".to_string(),
        ]);
    } else {
        args.push("push".to_string());
    }
    args.push(job.local_tag.clone());
    args.push(destination);
    args
}

/// The commands that remove what one build left in Buildah's storage, run
/// after every build, whether it succeeded or not.
///
/// In order: every working container (`rm --all`; the runner holds the
/// node's build lock, so none belongs to another build), the build's own
/// manifest list or image, then every unnamed image (`rmi --prune`: the
/// per-platform images a list pointed at, and multi-stage intermediates).
/// Named base images (`FROM golang:…`) survive, so the next build of the same
/// app starts warm; [`buildah_cache_wipe_args`] bounds them.
pub fn buildah_cleanup_commands(job: &BuildahJob) -> Vec<Vec<String>> {
    let buildah = |args: &[&str]| -> Vec<String> {
        std::iter::once("buildah")
            .chain(["--storage-driver", "vfs"])
            .chain(args.iter().copied())
            .map(str::to_string)
            .collect()
    };
    let own_image = if job.is_multi_platform() {
        buildah(&["manifest", "rm", &job.local_tag])
    } else {
        buildah(&["rmi", "--force", &job.local_tag])
    };
    vec![
        buildah(&["rm", "--all"]),
        own_image,
        buildah(&["rmi", "--prune"]),
    ]
}

/// Bytes used by the files under `root`, without following symlinks. A
/// missing directory holds nothing. Blocking: call it off the async runtime.
pub fn storage_size_bytes(root: &Path) -> std::io::Result<u64> {
    let mut total = 0u64;
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        for entry in entries {
            let entry = entry?;
            let file_type = entry.file_type()?;
            if file_type.is_dir() {
                pending.push(entry.path());
            } else if file_type.is_file() {
                total += entry.metadata()?.len();
            }
        }
    }
    Ok(total)
}

/// The command that empties Buildah's image cache, run when the storage root
/// is still over `[images] build_cache_max_bytes` after a build's cleanup.
pub fn buildah_cache_wipe_args() -> Vec<String> {
    [
        "buildah",
        "--storage-driver",
        "vfs",
        "rmi",
        "--all",
        "--force",
    ]
    .into_iter()
    .map(str::to_string)
    .collect()
}

/// Build the URL to download a context blob from Pickle.
///
/// The build node fetches this before running buildah. `scheme` is the
/// registry's own scheme (`"http"` or `"https"`), threaded from config
/// rather than hardcoded: against a TLS registry the old `http://` URLs
/// simply failed, and where they worked they moved the build context —
/// which is the caller's source tree — in the clear (O2).
pub fn context_download_url(scheme: &str, pickle_port: u16, digest: &str) -> String {
    // Uses the OCI blob GET endpoint. The "name" is _buildcontext
    // (a reserved namespace that doesn't clash with real images).
    format!("{scheme}://localhost:{pickle_port}/v2/{BUILD_CONTEXT_REPOSITORY}/blobs/{digest}")
}

/// Build the URL to download a context blob from a specific node's
/// Pickle registry (`address` is `host:port`). Used by a delegated
/// builder to fetch the context from the entry node — the address is
/// derived from cluster membership, never from the request body (JOB2).
pub fn context_download_url_at(scheme: &str, address: &str, digest: &str) -> String {
    format!("{scheme}://{address}/v2/{BUILD_CONTEXT_REPOSITORY}/blobs/{digest}")
}

/// Build the URL to upload a context blob to Pickle.
///
/// The CLI uploads the tarred context here before scheduling the build.
pub fn context_upload_url(scheme: &str, pickle_port: u16, digest: &str) -> String {
    format!(
        "{scheme}://localhost:{pickle_port}/v2/{BUILD_CONTEXT_REPOSITORY}/blobs/uploads/?digest={digest}"
    )
}

/// The URL `relish build` uploads its context to.
///
/// An explicit `--registry-port` means a registry on this host at that port.
/// Without one, a managed connection's declared registry forward wins (a
/// quickstart's `https://127.0.0.1:15050`, which leads to the node the CLI's
/// API forward reaches, so the build finds its context there). Otherwise it's
/// the default port on this host, which is right when relish runs on a node.
/// Before the forward was honoured, `relish build` on a quickstart host
/// uploaded to `localhost:5050`, where nothing listens.
pub fn cli_context_upload_url(
    scheme: &str,
    registry_port: Option<u16>,
    declared_registry: Option<&str>,
    digest: &str,
) -> String {
    match (registry_port, declared_registry) {
        (Some(port), _) => context_upload_url(scheme, port, digest),
        (None, Some(origin)) => match origin.trim_end_matches('/').split_once("://") {
            Some((declared_scheme, address)) => {
                context_upload_url_at(declared_scheme, address, digest)
            }
            None => context_upload_url_at(scheme, origin.trim_end_matches('/'), digest),
        },
        (None, None) => context_upload_url(scheme, DEFAULT_PICKLE_PORT, digest),
    }
}

/// Build the URL to upload a context blob to a specific node's Pickle
/// registry (`address` is `host:port`). Used by a delegating node to
/// transfer the context to the chosen builder (12b.2, JOB5): bare
/// `_buildcontext` blobs have no manifest, so nothing replicates them
/// — the delegator copies the blob across before the run request. The
/// address derives from cluster membership, never from request data.
pub fn context_upload_url_at(scheme: &str, address: &str, digest: &str) -> String {
    format!("{scheme}://{address}/v2/{BUILD_CONTEXT_REPOSITORY}/blobs/uploads/?digest={digest}")
}

// ---------------------------------------------------------------------------
// OCI image-layout upload (B1)
//
// A clustered `buildah push` to `docker://` could only authenticate with
// `--creds` (HTTP Basic): refused on a plaintext registry, and over TLS it
// would expose the service token in buildah's argv. So the runner exports the
// image to a local OCI layout and uploads it to the local registry through
// the bearer-carrying registry client. These helpers build the registry URLs
// and read the layout's index.
// ---------------------------------------------------------------------------

/// The monolithic-blob upload URL for the local registry: a single `POST`
/// with the blob body and its `digest` query stores a content-addressed blob.
pub fn oci_blob_upload_url(
    scheme: &str,
    pickle_port: u16,
    repository: &str,
    digest: &str,
) -> String {
    format!("{scheme}://localhost:{pickle_port}/v2/{repository}/blobs/uploads/?digest={digest}")
}

/// The manifest `PUT` URL for the local registry. `reference` is a tag or a
/// `sha256:` digest.
pub fn oci_manifest_put_url(
    scheme: &str,
    pickle_port: u16,
    repository: &str,
    reference: &str,
) -> String {
    format!("{scheme}://localhost:{pickle_port}/v2/{repository}/manifests/{reference}")
}

/// The top image (or image index) an OCI layout's `index.json` points at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OciLayoutTop {
    /// Digest of the top manifest, e.g. `sha256:…`.
    pub digest: String,
    /// Its media type, used as the `Content-Type` on the manifest `PUT`.
    pub media_type: Option<String>,
}

/// Parse an OCI layout `index.json`, returning the single top-level manifest
/// descriptor buildah wrote for the pushed tag.
///
/// A layout exported for one tag carries exactly one top manifest — either an
/// image manifest (single platform) or an image index (multi-platform). All
/// blobs it transitively references live under `blobs/sha256/`, so the caller
/// uploads every blob first and then `PUT`s this manifest by tag; Pickle's
/// manifest validation then finds each referenced blob (config, layers, or
/// sub-manifests) already present.
pub fn parse_oci_index(index_json: &[u8]) -> Result<OciLayoutTop, BuildError> {
    #[derive(serde::Deserialize)]
    struct Descriptor {
        digest: String,
        #[serde(rename = "mediaType")]
        media_type: Option<String>,
    }
    #[derive(serde::Deserialize)]
    struct Index {
        manifests: Vec<Descriptor>,
    }
    let index: Index = serde_json::from_slice(index_json).map_err(|e| BuildError::PushFailed {
        reason: format!("oci layout index.json is not valid json: {e}"),
    })?;
    let top = index
        .manifests
        .into_iter()
        .next()
        .ok_or_else(|| BuildError::PushFailed {
            reason: "oci layout index.json lists no manifests".to_string(),
        })?;
    Ok(OciLayoutTop {
        digest: top.digest,
        media_type: top.media_type,
    })
}

/// One platform's image manifest, named by an exported image index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlatformManifest {
    /// Digest of the platform's image manifest.
    pub digest: String,
    /// Its media type, used as the `Content-Type` on the manifest `PUT`.
    pub media_type: String,
    /// `os/architecture`, plus `/variant` when the index gives one.
    pub platform: String,
}

/// What an exported OCI layout holds: the top manifest, and for a
/// multi-platform build the platform manifests its index names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OciLayoutImage {
    /// The manifest `index.json` points at: an image or an image index.
    pub top: OciLayoutTop,
    /// Empty for a single-platform image.
    pub platform_manifests: Vec<PlatformManifest>,
    /// The architecture a single-platform image's config declares, if it
    /// declares one. `None` for an index, whose entries name theirs.
    pub architecture: Option<String>,
}

impl OciLayoutImage {
    /// Every manifest digest the upload published, the top one first. These
    /// are the digests the runner signs.
    pub fn manifest_digests(&self) -> Vec<&str> {
        std::iter::once(self.top.digest.as_str())
            .chain(self.platform_manifests.iter().map(|m| m.digest.as_str()))
            .collect()
    }
}

const OCI_IMAGE_MANIFEST_MEDIA_TYPE: &str = "application/vnd.oci.image.manifest.v1+json";

/// The fields of a manifest or index that tell them apart.
#[derive(serde::Deserialize)]
struct ManifestProbe {
    #[serde(rename = "mediaType")]
    media_type: Option<String>,
    manifests: Option<Vec<IndexEntry>>,
    config: Option<ConfigDescriptor>,
}

#[derive(serde::Deserialize)]
struct ConfigDescriptor {
    digest: String,
}

#[derive(serde::Deserialize)]
struct IndexEntry {
    digest: String,
    #[serde(rename = "mediaType")]
    media_type: Option<String>,
    platform: Option<IndexPlatform>,
}

#[derive(serde::Deserialize)]
struct IndexPlatform {
    os: String,
    architecture: String,
    variant: Option<String>,
}

fn layout_error(reason: String) -> BuildError {
    BuildError::PushFailed { reason }
}

/// The path of a blob inside an OCI layout, refusing a digest that isn't
/// `sha256:` plus 64 hex characters (a digest in `index.json` is data from
/// Buildah, and it becomes a path).
fn layout_blob_path(oci_dir: &Path, digest: &str) -> Result<PathBuf, BuildError> {
    let valid = crate::pickle::types::Digest::new(digest).map_err(|e| {
        layout_error(format!(
            "oci layout names an invalid digest {digest:?}: {e}"
        ))
    })?;
    let hex = valid.as_str().trim_start_matches("sha256:").to_string();
    Ok(oci_dir.join("blobs").join("sha256").join(hex))
}

fn read_manifest_probe(oci_dir: &Path, digest: &str) -> Result<ManifestProbe, BuildError> {
    let path = layout_blob_path(oci_dir, digest)?;
    let bytes = std::fs::read(&path)
        .map_err(|e| layout_error(format!("oci layout is missing manifest {digest}: {e}")))?;
    serde_json::from_slice(&bytes)
        .map_err(|e| layout_error(format!("manifest {digest} is not valid json: {e}")))
}

/// Read an exported OCI layout: the top manifest from `index.json`, and when
/// that is an image index, the platform manifests it lists.
///
/// Every platform manifest must be present in the layout, name its platform,
/// and be an image manifest: an index nested inside the index is refused, as
/// Pickle's pull resolves exactly one level.
pub fn read_oci_layout(oci_dir: &Path) -> Result<OciLayoutImage, BuildError> {
    let index_bytes = std::fs::read(oci_dir.join("index.json"))
        .map_err(|e| layout_error(format!("reading oci layout index.json: {e}")))?;
    let top = parse_oci_index(&index_bytes)?;
    let probe = read_manifest_probe(oci_dir, &top.digest)?;
    let Some(entries) = probe.manifests else {
        let architecture = match probe.config {
            Some(config) => {
                let bytes = std::fs::read(layout_blob_path(oci_dir, &config.digest)?)
                    .map_err(|e| layout_error(format!("oci layout is missing its config: {e}")))?;
                crate::grill::image::declared_architecture(&bytes)
            }
            None => None,
        };
        return Ok(OciLayoutImage {
            top,
            platform_manifests: Vec::new(),
            architecture,
        });
    };

    let mut platform_manifests = Vec::new();
    for entry in entries {
        let Some(platform) = entry.platform else {
            return Err(layout_error(format!(
                "image index entry {} names no platform",
                entry.digest
            )));
        };
        let child = read_manifest_probe(oci_dir, &entry.digest)?;
        if child.manifests.is_some() {
            return Err(layout_error(format!(
                "image index entry {} is itself an index",
                entry.digest
            )));
        }
        let platform = match platform.variant {
            Some(variant) => format!("{}/{}/{variant}", platform.os, platform.architecture),
            None => format!("{}/{}", platform.os, platform.architecture),
        };
        let media_type = entry
            .media_type
            .or(child.media_type)
            .unwrap_or_else(|| OCI_IMAGE_MANIFEST_MEDIA_TYPE.to_string());
        platform_manifests.push(PlatformManifest {
            digest: entry.digest,
            media_type,
            platform,
        });
    }
    // The top descriptor's media type drives the index PUT's Content-Type;
    // fall back to what the index says about itself.
    let top = OciLayoutTop {
        media_type: top.media_type.or(probe.media_type),
        ..top
    };
    Ok(OciLayoutImage {
        top,
        platform_manifests,
        architecture: None,
    })
}

/// Whether `variant` is one that `architecture` has.
///
/// Only the architectures whose variants we know are checked (`amd64`
/// levels, 32-bit `arm` versions, `arm64` versions); any other architecture
/// keeps whatever variant it names.
fn variant_fits_architecture(architecture: &str, variant: &str) -> bool {
    match architecture {
        "amd64" => matches!(variant, "v1" | "v2" | "v3" | "v4"),
        "arm" => matches!(variant, "v5" | "v6" | "v7" | "v8"),
        "arm64" => variant.starts_with("v8") || variant.starts_with("v9"),
        _ => true,
    }
}

/// Drop from an exported image index any platform variant its architecture
/// doesn't have, rewriting the index in the layout.
///
/// Buildah 1.33 (Ubuntu 24.04's), building a Dockerfile whose first stage
/// runs `FROM --platform=$BUILDPLATFORM` on arm64, copies that stage's `v8`
/// into every platform it builds, so the index says `linux/amd64/v8`. Pickle
/// ignores variants when a node pulls, but `relish images` would show the
/// wrong platform and a Docker or containerd client on amd64 finds no
/// manifest for `linux/amd64`. The platform manifests themselves are left
/// alone: their digests are what the index names and what gets signed.
///
/// A layout whose top manifest isn't an index, or whose variants all fit,
/// is left byte for byte. Otherwise the new index is written as a blob,
/// `index.json` points at it, and the old index blob is removed so the
/// upload doesn't carry it.
pub fn drop_foreign_platform_variants(oci_dir: &Path) -> Result<(), BuildError> {
    let layout_index_path = oci_dir.join("index.json");
    let layout_index_bytes = std::fs::read(&layout_index_path)
        .map_err(|e| layout_error(format!("reading oci layout index.json: {e}")))?;
    let mut layout_index: serde_json::Value = serde_json::from_slice(&layout_index_bytes)
        .map_err(|e| layout_error(format!("oci layout index.json is not valid json: {e}")))?;
    let top = parse_oci_index(&layout_index_bytes)?;
    let old_path = layout_blob_path(oci_dir, &top.digest)?;
    let old_bytes = std::fs::read(&old_path).map_err(|e| {
        layout_error(format!(
            "oci layout is missing manifest {}: {e}",
            top.digest
        ))
    })?;
    let mut image_index: serde_json::Value = serde_json::from_slice(&old_bytes)
        .map_err(|e| layout_error(format!("manifest {} is not valid json: {e}", top.digest)))?;
    let Some(entries) = image_index
        .get_mut("manifests")
        .and_then(|m| m.as_array_mut())
    else {
        return Ok(());
    };

    let mut changed = false;
    for platform in entries
        .iter_mut()
        .filter_map(|entry| entry.get_mut("platform"))
        .filter_map(|platform| platform.as_object_mut())
    {
        let architecture = platform
            .get("architecture")
            .and_then(|a| a.as_str())
            .unwrap_or_default()
            .to_string();
        let foreign = platform
            .get("variant")
            .and_then(|v| v.as_str())
            .is_some_and(|variant| !variant_fits_architecture(&architecture, variant));
        if foreign {
            platform.remove("variant");
            changed = true;
        }
    }
    if !changed {
        return Ok(());
    }

    let new_bytes = serde_json::to_vec(&image_index)
        .map_err(|e| layout_error(format!("encoding the image index failed: {e}")))?;
    let new_digest = digest_of(&new_bytes);
    std::fs::write(layout_blob_path(oci_dir, &new_digest)?, &new_bytes)
        .map_err(|e| layout_error(format!("writing the image index failed: {e}")))?;
    if let Some(descriptor) = layout_index.get_mut("manifests").and_then(|m| m.get_mut(0)) {
        descriptor["digest"] = serde_json::json!(new_digest);
        descriptor["size"] = serde_json::json!(new_bytes.len());
    }
    let layout_index_bytes = serde_json::to_vec(&layout_index)
        .map_err(|e| layout_error(format!("encoding index.json failed: {e}")))?;
    std::fs::write(&layout_index_path, layout_index_bytes)
        .map_err(|e| layout_error(format!("writing index.json failed: {e}")))?;
    std::fs::remove_file(&old_path)
        .map_err(|e| layout_error(format!("removing the old image index failed: {e}")))?;
    Ok(())
}

/// `os/architecture` of a platform string, dropping any variant, so
/// `linux/arm64` matches an export that says `linux/arm64/v8`.
fn os_and_architecture(platform: &str) -> String {
    platform.split('/').take(2).collect::<Vec<_>>().join("/")
}

/// Check that an export carries every platform the build asked for.
///
/// A build for one platform exports one image, whose config must declare an
/// architecture that platform's nodes run, by the rule they check it with.
/// One that declares none passes, as it does on a node. A multi-platform
/// build must export an index naming each requested platform: this is the
/// check that would have caught `buildah push` quietly exporting only the
/// builder's own architecture.
///
/// It trusts what Buildah wrote. Buildah declares the platform it was asked
/// for, so a last stage whose `FROM` pins another one still passes.
pub fn check_exported_platforms(
    requested: &[String],
    image: &OciLayoutImage,
) -> Result<(), BuildError> {
    if let ([platform], []) = (requested, image.platform_manifests.as_slice()) {
        let wanted = platform.split('/').nth(1).unwrap_or_default();
        return match &image.architecture {
            Some(declared) if !crate::grill::image::architecture_runs_on(declared, wanted) => {
                Err(BuildError::MissingPlatforms {
                    missing: requested.to_vec(),
                    exported: crate::grill::image::offered_platforms([(
                        "linux",
                        declared.as_str(),
                    )]),
                })
            }
            _ => Ok(()),
        };
    }
    let exported: Vec<String> = image
        .platform_manifests
        .iter()
        .map(|m| m.platform.clone())
        .collect();
    let exported_short: Vec<String> = exported.iter().map(|p| os_and_architecture(p)).collect();
    let missing: Vec<String> = requested
        .iter()
        .filter(|p| !exported_short.contains(&os_and_architecture(p)))
        .cloned()
        .collect();
    if missing.is_empty() {
        Ok(())
    } else {
        Err(BuildError::MissingPlatforms { missing, exported })
    }
}

/// Upload an exported OCI layout to the local registry, presenting `bearer`
/// (the internal service token) as the write credential (B1).
///
/// `buildah push` could only present the service token as HTTP Basic
/// `--creds`, which Pickle refuses over plaintext and which would expose the
/// token on Buildah's command line over TLS. So the runner exports a local
/// layout and this uploads it, in the order Pickle's manifest validation
/// needs:
///
/// 1. every blob under `blobs/sha256/` (configs, layers, manifests);
/// 2. for an image index, each platform manifest `PUT` by its digest, which
///    makes it a catalogue entry a node can pull by digest;
/// 3. the top manifest `PUT` under `tag`.
///
/// Returns what was published, so the caller can sign every manifest.
#[allow(clippy::too_many_arguments)]
pub async fn upload_oci_layout(
    client: &reqwest::Client,
    scheme: &str,
    port: u16,
    repository: &str,
    tag: &str,
    oci_dir: &Path,
    bearer: Option<&str>,
) -> Result<OciLayoutImage, BuildError> {
    let with_bearer = |req: reqwest::RequestBuilder| match bearer {
        Some(token) => req.bearer_auth(token),
        None => req,
    };

    let layout_dir = oci_dir.to_path_buf();
    let image = tokio::task::spawn_blocking(move || read_oci_layout(&layout_dir))
        .await
        .map_err(|e| layout_error(format!("reading the oci layout failed: {e}")))??;

    let blobs_dir = oci_dir.join("blobs").join("sha256");
    let mut entries = tokio::fs::read_dir(&blobs_dir)
        .await
        .map_err(|e| layout_error(format!("reading oci layout blobs: {e}")))?;
    while let Some(entry) = entries
        .next_entry()
        .await
        .map_err(|e| layout_error(format!("reading oci layout blobs: {e}")))?
    {
        if !entry.file_type().await.is_ok_and(|t| t.is_file()) {
            continue;
        }
        let path = entry.path();
        let Some(hex) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let digest = format!("sha256:{hex}");
        let body = tokio::fs::read(&path)
            .await
            .map_err(|e| layout_error(format!("reading blob {digest}: {e}")))?;
        let url = oci_blob_upload_url(scheme, port, repository, &digest);
        let response = with_bearer(client.post(&url).body(body))
            .send()
            .await
            .map_err(|e| layout_error(format!("blob {digest} upload failed: {e}")))?;
        if !response.status().is_success() {
            return Err(layout_error(format!(
                "registry refused blob {digest}: {}",
                response.status()
            )));
        }
    }

    // The manifest bytes must be exactly what Buildah wrote (the digest must
    // match), so they come straight from the blob files.
    let put_manifest = |reference: String, digest: String, media_type: Option<String>| {
        let with_bearer = &with_bearer;
        let blobs_dir = &blobs_dir;
        async move {
            let hex = digest.trim_start_matches("sha256:");
            let bytes = tokio::fs::read(blobs_dir.join(hex))
                .await
                .map_err(|e| layout_error(format!("reading manifest {digest}: {e}")))?;
            let url = oci_manifest_put_url(scheme, port, repository, &reference);
            let mut request = client.put(&url).body(bytes);
            if let Some(media_type) = media_type {
                request = request.header("content-type", media_type);
            }
            let response = with_bearer(request)
                .send()
                .await
                .map_err(|e| layout_error(format!("manifest {reference} put failed: {e}")))?;
            if !response.status().is_success() {
                let status = response.status();
                let body = response.text().await.unwrap_or_default();
                return Err(layout_error(format!(
                    "registry refused manifest {reference} ({status}): {body}"
                )));
            }
            Ok::<(), BuildError>(())
        }
    };

    for manifest in &image.platform_manifests {
        put_manifest(
            manifest.digest.clone(),
            manifest.digest.clone(),
            Some(manifest.media_type.clone()),
        )
        .await?;
    }
    put_manifest(
        tag.to_string(),
        image.top.digest.clone(),
        image.top.media_type.clone(),
    )
    .await?;
    Ok(image)
}

/// The registry repository a `pickle://` destination pushes to.
///
/// `pickle://team-a/api:v1` pushes to repository `team-a/api`. The build
/// submit handler holds this name to the caller's token scope with the same
/// rule a direct `docker push` meets
/// ([`crate::pickle::registry_auth::check_repository_scope`]), taken from the
/// destination itself and never from a self-declared build field, because
/// the runner pushes the finished image with the node's unscoped service
/// token.
pub fn destination_repository(spec: &BuildSpec) -> Result<String, BuildError> {
    Ok(parse_pickle_destination(&spec.destination)?.name)
}

/// Check that a build's namespace is allowed to push to the destination,
/// and that the namespace the destination names exists.
///
/// A build that declares a `namespace` must push into it
/// ([`crate::config::build::check_destination_namespace`]); the submit
/// handler also runs that check on its own, without a council.
pub fn check_namespace_scope(
    spec: &BuildSpec,
    existing_namespaces: &[String],
) -> Result<(), BuildError> {
    crate::config::build::check_destination_namespace(spec)?;
    let dest = parse_pickle_destination(&spec.destination)?;

    if let Some((ns_prefix, _)) = dest.name.split_once('/')
        && !existing_namespaces.iter().any(|n| n == ns_prefix)
    {
        return Err(BuildError::UnknownNamespace {
            namespace: ns_prefix.to_string(),
        });
    }

    Ok(())
}

/// Build arguments formatted for the builder container's environment.
pub fn build_args_to_env(spec: &BuildSpec) -> Vec<String> {
    spec.args
        .iter()
        .map(|(k, v)| format!("BUILD_ARG_{k}={v}"))
        .collect()
}

/// Resolve the full Dockerfile path from the build spec.
pub fn resolve_dockerfile(spec: &BuildSpec) -> PathBuf {
    spec.context.join(&spec.dockerfile)
}

/// Check that a Dockerfile path is a plain relative path — no absolute
/// prefix, no `..` — so joining it onto a context directory can never
/// resolve outside that directory (JOB6).
pub fn validate_dockerfile_path(dockerfile: &str) -> Result<(), BuildError> {
    let path = Path::new(dockerfile);
    let confined = !dockerfile.is_empty()
        && path.is_relative()
        && path
            .components()
            .all(|c| matches!(c, Component::Normal(_) | Component::CurDir));
    if confined {
        Ok(())
    } else {
        Err(BuildError::DockerfileOutsideContext {
            path: dockerfile.to_string(),
        })
    }
}

/// Resolve a Dockerfile inside an extracted context directory and prove
/// it stays inside it. Canonicalises both sides, so even a path that
/// sneaks past the component check (or a directory swapped for a
/// symlink) cannot point Buildah at a file outside the context.
pub fn confine_dockerfile(context_dir: &Path, dockerfile: &str) -> Result<PathBuf, BuildError> {
    validate_dockerfile_path(dockerfile)?;
    let context = context_dir.canonicalize()?;
    let resolved =
        context
            .join(dockerfile)
            .canonicalize()
            .map_err(|_| BuildError::DockerfileNotFound {
                path: dockerfile.to_string(),
            })?;
    if resolved.starts_with(&context) {
        Ok(resolved)
    } else {
        Err(BuildError::DockerfileOutsideContext {
            path: dockerfile.to_string(),
        })
    }
}

/// Map a tar entry path to a safe relative path under the extraction
/// root: only normal components (and `.`) survive; absolute paths and
/// `..` are rejected outright.
fn sanitise_entry_path(path: &Path) -> Result<PathBuf, BuildError> {
    let mut safe = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => safe.push(part),
            Component::CurDir => {}
            _ => {
                return Err(BuildError::UnsafeContextEntry {
                    path: path.display().to_string(),
                    reason: "path escapes the extraction directory".to_string(),
                });
            }
        }
    }
    Ok(safe)
}

/// Copy at most `budget` bytes from `reader` to `writer`, returning the
/// number written. Counting *written* bytes (not header sizes) is what
/// stops a sparse-file bomb: the archive can claim any size it likes,
/// but the bytes that actually land on disk are bounded.
fn copy_capped<R: std::io::Read, W: std::io::Write>(
    reader: &mut R,
    writer: &mut W,
    budget: u64,
    limit_bytes: u64,
) -> Result<u64, BuildError> {
    let mut written = 0u64;
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let n = reader.read(&mut buffer)?;
        if n == 0 {
            return Ok(written);
        }
        written += n as u64;
        if written > budget {
            return Err(BuildError::ContextTooLarge { limit_bytes });
        }
        writer.write_all(&buffer[..n])?;
    }
}

/// Unpack a build-context tar into `dest` with hard bounds (JOB6).
///
/// Only regular files and directories are extracted — symlinks, hard
/// links, devices and FIFOs are rejected, so nothing inside the context
/// can point outside it. Entry paths must stay under `dest`, cumulative
/// *written* bytes are capped at `max_bytes`, the entry count is capped
/// at [`MAX_CONTEXT_ENTRIES`], and setuid/setgid/sticky bits are
/// stripped from file modes.
pub fn unpack_context<R: std::io::Read>(
    reader: R,
    dest: &Path,
    max_bytes: u64,
) -> Result<(), BuildError> {
    std::fs::create_dir_all(dest)?;
    let mut archive = tar::Archive::new(reader);
    let mut budget = max_bytes;
    let mut entries_seen = 0usize;

    for entry in archive.entries()? {
        let mut entry = entry?;
        entries_seen += 1;
        if entries_seen > MAX_CONTEXT_ENTRIES {
            return Err(BuildError::ContextTooManyEntries {
                limit: MAX_CONTEXT_ENTRIES,
            });
        }

        let raw_path = entry.path()?.into_owned();
        let safe_path = sanitise_entry_path(&raw_path)?;
        match entry.header().entry_type() {
            tar::EntryType::Directory => {
                std::fs::create_dir_all(dest.join(&safe_path))?;
            }
            tar::EntryType::Regular => {
                let out_path = dest.join(&safe_path);
                if let Some(parent) = out_path.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                let mut out = std::fs::File::create(&out_path)?;
                let written = copy_capped(&mut entry, &mut out, budget, max_bytes)?;
                budget -= written;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    // Keep rwx bits only: a context must never install a
                    // setuid binary onto the build node.
                    let mode = entry.header().mode().unwrap_or(0o644) & 0o777;
                    std::fs::set_permissions(&out_path, std::fs::Permissions::from_mode(mode))?;
                }
            }
            other => {
                return Err(BuildError::UnsafeContextEntry {
                    path: raw_path.display().to_string(),
                    reason: format!("entry type {other:?} is not allowed in a build context"),
                });
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::{Path, PathBuf};

    use super::*;

    fn spec_with_destination(dest: &str) -> BuildSpec {
        BuildSpec {
            context: PathBuf::from("."),
            dockerfile: "Dockerfile".into(),
            destination: dest.into(),
            args: BTreeMap::new(),
            namespace: None,
            platform: vec!["linux/amd64".into(), "linux/arm64".into()],
        }
    }

    fn spec_with_args(args: BTreeMap<String, String>) -> BuildSpec {
        BuildSpec {
            context: PathBuf::from("./src"),
            dockerfile: "Dockerfile.prod".into(),
            destination: "pickle://myapp:v1".into(),
            args,
            namespace: None,
            platform: vec!["linux/amd64".into(), "linux/arm64".into()],
        }
    }

    // --- validate_build ---

    #[test]
    fn validate_build_accepts_pickle_destination() {
        let spec = spec_with_destination("pickle://myapp:v1");
        let dest = validate_build(&spec).unwrap();
        assert_eq!(dest.name, "myapp");
        assert_eq!(dest.tag, "v1");
    }

    #[test]
    fn validate_build_rejects_non_pickle() {
        let spec = spec_with_destination("docker://myapp:v1");
        assert!(validate_build(&spec).is_err());
    }

    /// The path is the client's, and a node that looked would fail a build it
    /// can do, and tell the caller what's on its disk (#3439).
    #[test]
    fn a_node_accepts_a_context_that_only_the_client_has() {
        let node = tempfile::tempdir().unwrap();
        let mut spec = spec_with_destination("pickle://myapp:v1");
        // One that isn't on this disk, and one that is but has no Dockerfile.
        for context in [node.path().join("gone"), node.path().to_path_buf()] {
            spec.context = context;
            assert_eq!(validate_build(&spec).unwrap().name, "myapp");
            execute_build(&spec, "sha256:abc", None).unwrap();
        }
    }

    // --- tar_context ---

    #[test]
    fn tar_context_creates_archive() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("Dockerfile"), "FROM alpine\n").unwrap();
        std::fs::write(dir.path().join("app.py"), "print('hello')\n").unwrap();

        let archive = tar_context(dir.path()).unwrap();
        assert!(!archive.is_empty());

        // Verify we can list entries
        let mut tar = tar::Archive::new(archive.as_slice());
        let names: Vec<String> = tar
            .entries()
            .unwrap()
            .filter_map(|e| e.ok())
            .filter_map(|e| e.path().ok().map(|p| p.to_string_lossy().to_string()))
            .collect();
        assert!(names.iter().any(|n| n.contains("Dockerfile")));
        assert!(names.iter().any(|n| n.contains("app.py")));
    }

    #[test]
    fn tar_context_rejects_missing_dir() {
        let result = tar_context(Path::new("/nonexistent/build/context"));
        assert!(matches!(result, Err(BuildError::ContextNotFound { .. })));
    }

    // --- digest_of ---

    #[test]
    fn digest_of_is_deterministic() {
        let d1 = digest_of(b"hello world");
        let d2 = digest_of(b"hello world");
        assert_eq!(d1, d2);
        assert!(d1.starts_with("sha256:"));
    }

    #[test]
    fn digest_of_different_data_differs() {
        assert_ne!(digest_of(b"hello"), digest_of(b"world"));
    }

    #[test]
    fn digest_of_matches_the_fips_known_answer() {
        assert_eq!(
            digest_of(b"abc"),
            "sha256:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    // --- execute_build ---

    #[test]
    fn execute_build_produces_valid_job() {
        let spec = spec_with_destination("pickle://myapp:v2");
        let job = execute_build(&spec, "sha256:abc123", Some(9117)).unwrap();
        assert_eq!(job.destination.name, "myapp");
        assert_eq!(job.destination.tag, "v2");
        assert_eq!(job.local_tag, "localhost:9117/myapp:v2");
        assert_eq!(job.context_blob_digest, "sha256:abc123");
    }

    #[test]
    fn execute_build_uses_default_port() {
        let spec = spec_with_destination("pickle://app:latest");
        let job = execute_build(&spec, "sha256:abc", None).unwrap();
        // Defaults to the Pickle registry port (5050), not the Bun API
        // port — see the X1 regression note on DEFAULT_PICKLE_PORT.
        assert!(job.local_tag.contains("5050"));
    }

    // --- buildah_build_args ---

    #[test]
    fn buildah_build_cmd_uses_vfs_storage() {
        let spec = spec_with_destination("pickle://app:v1");
        let job = execute_build(&spec, "sha256:abc", None).unwrap();
        assert!(job.build_cmd.contains(&"--storage-driver".to_string()));
        assert!(job.build_cmd.contains(&"vfs".to_string()));
    }

    #[test]
    fn buildah_build_cmd_includes_dockerfile() {
        let spec = BuildSpec {
            context: PathBuf::from("."),
            dockerfile: "Dockerfile.prod".into(),
            destination: "pickle://app:v1".into(),
            args: BTreeMap::new(),
            namespace: None,
            platform: vec!["linux/amd64".into()],
        };
        let job = execute_build(&spec, "sha256:abc", None).unwrap();
        let f_idx = job.build_cmd.iter().position(|a| a == "-f").unwrap();
        assert_eq!(job.build_cmd[f_idx + 1], "Dockerfile.prod");
    }

    #[test]
    fn buildah_build_cmd_includes_build_args() {
        let mut args = BTreeMap::new();
        args.insert("VERSION".to_string(), "1.78".to_string());
        args.insert("FEATURES".to_string(), "ebpf".to_string());
        let spec = spec_with_args(args);
        let job = execute_build(&spec, "sha256:abc", None).unwrap();

        let build_arg_count = job
            .build_cmd
            .iter()
            .filter(|a| a.as_str() == "--build-arg")
            .count();
        assert_eq!(build_arg_count, 2);
        assert!(job.build_cmd.iter().any(|a| a == "VERSION=1.78"));
        assert!(job.build_cmd.iter().any(|a| a == "FEATURES=ebpf"));
    }

    #[test]
    fn buildah_build_cmd_ends_with_context_dot() {
        let spec = spec_with_destination("pickle://app:v1");
        let job = execute_build(&spec, "sha256:abc", None).unwrap();
        assert_eq!(job.build_cmd.last().unwrap(), ".");
    }

    fn job_for_platforms(platforms: &[&str]) -> BuildahJob {
        let mut spec = spec_with_destination("pickle://myapp:v3");
        spec.platform = platforms.iter().map(|p| p.to_string()).collect();
        execute_build(&spec, "sha256:abc", Some(5000)).unwrap()
    }

    /// B1: the clustered runner exports the image to a local OCI layout dir
    /// (`oci:{dir}:{tag}`) instead of a `docker://` push, because buildah
    /// cannot present the service-token bearer that Pickle requires for writes.
    #[test]
    fn a_single_platform_build_exports_its_image_to_a_local_layout() {
        let job = job_for_platforms(&["linux/amd64"]);
        let cmd = buildah_export_to_oci_args(&job, Path::new("/build/oci"));
        assert_eq!(
            cmd,
            [
                "buildah",
                "--storage-driver",
                "vfs",
                "push",
                "localhost:5000/myapp:v3",
                "oci:/build/oci:v3"
            ]
        );
        assert!(!cmd.iter().any(|a| a.starts_with("--tls-verify")));
    }

    /// `buildah push` of a manifest list exports only the builder's own
    /// platform; `manifest push --all` exports every one.
    #[test]
    fn a_multi_platform_build_exports_the_whole_manifest_list() {
        let job = job_for_platforms(&["linux/amd64", "linux/arm64"]);
        let cmd = buildah_export_to_oci_args(&job, Path::new("/build/oci"));
        assert_eq!(
            cmd,
            [
                "buildah",
                "--storage-driver",
                "vfs",
                "manifest",
                "push",
                "--all",
                "localhost:5000/myapp:v3",
                "oci:/build/oci:v3"
            ]
        );
    }

    #[test]
    fn storage_flags_go_before_the_subcommand() {
        let storage = BuildahStorage::under(Path::new("/data/buildah"));
        let job = job_for_platforms(&["linux/amd64", "linux/arm64"]);
        let cmd = with_buildah_storage(&job.build_cmd, &storage);
        assert_eq!(
            cmd[..6],
            [
                "buildah",
                "--root",
                "/data/buildah/root",
                "--runroot",
                "/data/buildah/run",
                "bud"
            ]
        );
        assert!(with_buildah_storage(&[], &storage).is_empty());
    }

    #[test]
    fn cleanup_removes_the_manifest_list_of_a_multi_platform_build() {
        let job = job_for_platforms(&["linux/amd64", "linux/arm64"]);
        let commands = buildah_cleanup_commands(&job);
        let tails: Vec<Vec<&str>> = commands
            .iter()
            .map(|c| c[3..].iter().map(String::as_str).collect())
            .collect();
        assert_eq!(
            tails,
            vec![
                vec!["rm", "--all"],
                vec!["manifest", "rm", "localhost:5000/myapp:v3"],
                vec!["rmi", "--prune"],
            ]
        );
        assert!(
            commands
                .iter()
                .all(|c| c[..3] == ["buildah", "--storage-driver", "vfs"])
        );
    }

    #[test]
    fn cleanup_removes_the_image_of_a_single_platform_build() {
        let job = job_for_platforms(&["linux/arm64"]);
        let commands = buildah_cleanup_commands(&job);
        assert_eq!(
            commands[1][3..],
            ["rmi", "--force", "localhost:5000/myapp:v3"]
        );
    }

    #[test]
    fn the_cache_wipe_removes_every_image() {
        assert_eq!(
            buildah_cache_wipe_args(),
            [
                "buildah",
                "--storage-driver",
                "vfs",
                "rmi",
                "--all",
                "--force"
            ]
        );
    }

    #[test]
    fn storage_size_counts_files_in_nested_directories() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("a/b")).unwrap();
        std::fs::write(dir.path().join("top"), vec![0u8; 100]).unwrap();
        std::fs::write(dir.path().join("a/b/deep"), vec![0u8; 23]).unwrap();
        assert_eq!(storage_size_bytes(dir.path()).unwrap(), 123);
        assert_eq!(
            storage_size_bytes(&dir.path().join("missing")).unwrap(),
            0,
            "a root Buildah never created holds nothing"
        );
    }

    #[cfg(unix)]
    #[test]
    fn storage_size_does_not_follow_symlinks() {
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("big"), vec![0u8; 4096]).unwrap();
        let dir = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), dir.path().join("link")).unwrap();
        assert_eq!(storage_size_bytes(dir.path()).unwrap(), 0);
    }

    // --- exported OCI layouts ---

    /// Write `bytes` into a layout's blob directory, returning its digest.
    fn write_layout_blob(dir: &Path, bytes: &[u8]) -> String {
        let digest = digest_of(bytes);
        let blobs = dir.join("blobs").join("sha256");
        std::fs::create_dir_all(&blobs).unwrap();
        std::fs::write(blobs.join(digest.trim_start_matches("sha256:")), bytes).unwrap();
        digest
    }

    fn write_layout_index(dir: &Path, top_digest: &str, top_media_type: &str) {
        let index = serde_json::json!({
            "schemaVersion": 2,
            "manifests": [{ "mediaType": top_media_type, "digest": top_digest, "size": 1 }],
        });
        std::fs::write(dir.join("index.json"), index.to_string()).unwrap();
    }

    fn image_manifest(architecture: &str) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.manifest.v1+json",
            "config": { "digest": digest_of(architecture.as_bytes()), "size": 5 },
            "layers": [],
        }))
        .unwrap()
    }

    /// A layout holding an index over `platforms` (`(os/arch, variant)`).
    fn write_multi_platform_layout(dir: &Path, platforms: &[(&str, Option<&str>)]) -> String {
        let entries: Vec<serde_json::Value> = platforms
            .iter()
            .map(|(platform, variant)| {
                let (os, architecture) = platform.split_once('/').unwrap();
                let manifest = image_manifest(architecture);
                let digest = write_layout_blob(dir, &manifest);
                let mut platform = serde_json::json!({ "os": os, "architecture": architecture });
                if let Some(variant) = variant {
                    platform["variant"] = serde_json::json!(variant);
                }
                serde_json::json!({
                    "mediaType": "application/vnd.oci.image.manifest.v1+json",
                    "digest": digest,
                    "size": manifest.len(),
                    "platform": platform,
                })
            })
            .collect();
        let index = serde_json::to_vec(&serde_json::json!({
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.index.v1+json",
            "manifests": entries,
        }))
        .unwrap();
        let index_digest = write_layout_blob(dir, &index);
        write_layout_index(
            dir,
            &index_digest,
            "application/vnd.oci.image.index.v1+json",
        );
        index_digest
    }

    #[test]
    fn a_single_image_layout_has_no_platform_manifests() {
        let dir = tempfile::tempdir().unwrap();
        let digest = write_layout_blob(dir.path(), &image_manifest("amd64"));
        write_layout_blob(dir.path(), b"amd64");
        write_layout_index(dir.path(), &digest, OCI_IMAGE_MANIFEST_MEDIA_TYPE);
        let image = read_oci_layout(dir.path()).unwrap();
        assert_eq!(image.top.digest, digest);
        assert!(image.platform_manifests.is_empty());
        assert_eq!(image.manifest_digests(), vec![digest.as_str()]);
    }

    #[test]
    fn an_index_layout_lists_every_platform_manifest() {
        let dir = tempfile::tempdir().unwrap();
        let index_digest = write_multi_platform_layout(
            dir.path(),
            &[("linux/amd64", None), ("linux/arm64", Some("v8"))],
        );
        let image = read_oci_layout(dir.path()).unwrap();
        assert_eq!(image.top.digest, index_digest);
        assert_eq!(
            image.top.media_type.as_deref(),
            Some("application/vnd.oci.image.index.v1+json")
        );
        let platforms: Vec<&str> = image
            .platform_manifests
            .iter()
            .map(|m| m.platform.as_str())
            .collect();
        assert_eq!(platforms, vec!["linux/amd64", "linux/arm64/v8"]);
        assert_eq!(image.manifest_digests().len(), 3);
        assert_eq!(image.manifest_digests()[0], index_digest);
    }

    #[test]
    fn an_index_naming_a_manifest_missing_from_the_layout_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        write_multi_platform_layout(dir.path(), &[("linux/amd64", None)]);
        let image = read_oci_layout(dir.path()).unwrap();
        let hex = image.platform_manifests[0]
            .digest
            .trim_start_matches("sha256:");
        std::fs::remove_file(dir.path().join("blobs/sha256").join(hex)).unwrap();
        let err = read_oci_layout(dir.path()).unwrap_err();
        assert!(err.to_string().contains("missing manifest"), "{err}");
    }

    #[test]
    fn an_index_entry_without_a_platform_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let manifest = image_manifest("amd64");
        let digest = write_layout_blob(dir.path(), &manifest);
        let index = serde_json::to_vec(&serde_json::json!({
            "schemaVersion": 2,
            "manifests": [{ "digest": digest, "size": manifest.len() }],
        }))
        .unwrap();
        let index_digest = write_layout_blob(dir.path(), &index);
        write_layout_index(
            dir.path(),
            &index_digest,
            "application/vnd.oci.image.index.v1+json",
        );
        let err = read_oci_layout(dir.path()).unwrap_err();
        assert!(err.to_string().contains("names no platform"), "{err}");
    }

    /// The platforms `read_oci_layout` reports for a layout.
    fn layout_platforms(dir: &Path) -> Vec<String> {
        read_oci_layout(dir)
            .unwrap()
            .platform_manifests
            .into_iter()
            .map(|m| m.platform)
            .collect()
    }

    #[test]
    fn a_builder_stage_variant_is_dropped_from_the_foreign_architecture() {
        // Buildah 1.33 on arm64, building `FROM --platform=$BUILDPLATFORM`
        // for amd64, copies the builder's `v8` into the amd64 entry.
        let dir = tempfile::tempdir().unwrap();
        let before = write_multi_platform_layout(
            dir.path(),
            &[("linux/amd64", Some("v8")), ("linux/arm64", Some("v8"))],
        );
        drop_foreign_platform_variants(dir.path()).unwrap();

        assert_eq!(
            layout_platforms(dir.path()),
            vec!["linux/amd64", "linux/arm64/v8"]
        );
        let image = read_oci_layout(dir.path()).unwrap();
        assert_ne!(image.top.digest, before, "new bytes, new digest");
        let hex = image.top.digest.trim_start_matches("sha256:");
        let bytes = std::fs::read(dir.path().join("blobs/sha256").join(hex)).unwrap();
        assert_eq!(digest_of(&bytes), image.top.digest);
        let old = dir
            .path()
            .join("blobs/sha256")
            .join(before.trim_start_matches("sha256:"));
        assert!(!old.exists(), "the stale index isn't uploaded");
        let index: serde_json::Value =
            serde_json::from_slice(&std::fs::read(dir.path().join("index.json")).unwrap()).unwrap();
        assert_eq!(index["manifests"][0]["size"], bytes.len());
    }

    #[test]
    fn variants_that_belong_to_their_architecture_are_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let before = write_multi_platform_layout(
            dir.path(),
            &[
                ("linux/amd64", None),
                ("linux/arm64", Some("v8")),
                ("linux/arm", Some("v7")),
                ("linux/amd64", Some("v3")),
            ],
        );
        drop_foreign_platform_variants(dir.path()).unwrap();
        assert_eq!(read_oci_layout(dir.path()).unwrap().top.digest, before);
    }

    #[test]
    fn a_single_image_layout_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let digest = write_layout_blob(dir.path(), &image_manifest("amd64"));
        write_layout_blob(dir.path(), b"amd64");
        write_layout_index(dir.path(), &digest, OCI_IMAGE_MANIFEST_MEDIA_TYPE);
        drop_foreign_platform_variants(dir.path()).unwrap();
        assert_eq!(read_oci_layout(dir.path()).unwrap().top.digest, digest);
    }

    #[test]
    fn a_nested_index_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let inner = write_multi_platform_layout(dir.path(), &[("linux/amd64", None)]);
        let outer = serde_json::to_vec(&serde_json::json!({
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.index.v1+json",
            "manifests": [{
                "digest": inner,
                "size": 1,
                "platform": { "os": "linux", "architecture": "amd64" },
            }],
        }))
        .unwrap();
        let outer_digest = write_layout_blob(dir.path(), &outer);
        write_layout_index(
            dir.path(),
            &outer_digest,
            "application/vnd.oci.image.index.v1+json",
        );
        let err = read_oci_layout(dir.path()).unwrap_err();
        assert!(err.to_string().contains("itself an index"), "{err}");
    }

    #[test]
    fn a_layout_digest_that_is_not_sha256_hex_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        write_layout_index(
            dir.path(),
            "sha256:../../etc/passwd",
            OCI_IMAGE_MANIFEST_MEDIA_TYPE,
        );
        let err = read_oci_layout(dir.path()).unwrap_err();
        assert!(err.to_string().contains("invalid digest"), "{err}");
    }

    fn requested(platforms: &[&str]) -> Vec<String> {
        platforms.iter().map(|p| p.to_string()).collect()
    }

    #[test]
    fn an_export_with_every_requested_platform_passes() {
        let dir = tempfile::tempdir().unwrap();
        write_multi_platform_layout(
            dir.path(),
            &[("linux/amd64", None), ("linux/arm64", Some("v8"))],
        );
        let image = read_oci_layout(dir.path()).unwrap();
        check_exported_platforms(&requested(&["linux/amd64", "linux/arm64"]), &image).unwrap();
    }

    /// The bug this change fixes: `buildah push` of a list exported one
    /// platform. The runner now fails such a build instead of storing it.
    #[test]
    fn an_export_missing_a_requested_platform_fails() {
        let dir = tempfile::tempdir().unwrap();
        write_multi_platform_layout(dir.path(), &[("linux/arm64", None)]);
        let image = read_oci_layout(dir.path()).unwrap();
        let err = check_exported_platforms(&requested(&["linux/amd64", "linux/arm64"]), &image)
            .unwrap_err();
        match err {
            BuildError::MissingPlatforms { missing, exported } => {
                assert_eq!(missing, vec!["linux/amd64"]);
                assert_eq!(exported, vec!["linux/arm64"]);
            }
            other => panic!("unexpected error: {other}"),
        }
    }

    /// A layout holding one image, whose config is `config`.
    fn write_single_image_layout(dir: &Path, config: &serde_json::Value) -> OciLayoutImage {
        let config = write_layout_blob(dir, config.to_string().as_bytes());
        let manifest = serde_json::json!({
            "schemaVersion": 2,
            "mediaType": OCI_IMAGE_MANIFEST_MEDIA_TYPE,
            "config": { "digest": config, "size": 1 },
            "layers": [],
        });
        let digest = write_layout_blob(dir, manifest.to_string().as_bytes());
        write_layout_index(dir, &digest, OCI_IMAGE_MANIFEST_MEDIA_TYPE);
        read_oci_layout(dir).unwrap()
    }

    /// #3376: one platform is the usual build, and its export has no index
    /// to look in, so its config is checked as the nodes will check it.
    #[test]
    fn a_one_platform_export_must_be_for_the_platform_asked_for() {
        for (declared, platform, passes) in [
            (Some("arm64"), "linux/arm64", true),
            (Some("arm64"), "linux/arm64/v8", true),
            (Some("aarch64"), "linux/arm64", true),
            (Some("amd64"), "linux/arm64", false),
            (Some("amd64"), "linux/arm64/v8", false),
            (Some("arm64"), "linux/amd64", false),
            (None, "linux/arm64", true),
            (Some(""), "linux/arm64", true),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let config = declared.map_or(
                serde_json::json!({ "os": "linux" }),
                |architecture| serde_json::json!({ "os": "linux", "architecture": architecture }),
            );
            let image = write_single_image_layout(dir.path(), &config);
            match check_exported_platforms(&requested(&[platform]), &image) {
                Ok(()) => assert!(passes, "{declared:?} for {platform} must fail"),
                Err(BuildError::MissingPlatforms { missing, exported }) => {
                    assert!(!passes, "{declared:?} for {platform} must pass");
                    assert_eq!(missing, [platform]);
                    assert_eq!(exported, [format!("linux/{}", declared.unwrap())]);
                }
                Err(other) => panic!("unexpected error: {other}"),
            }
        }
    }

    #[test]
    fn a_single_image_export_fails_a_multi_platform_build() {
        let dir = tempfile::tempdir().unwrap();
        let digest = write_layout_blob(dir.path(), &image_manifest("arm64"));
        write_layout_blob(dir.path(), b"arm64");
        write_layout_index(dir.path(), &digest, OCI_IMAGE_MANIFEST_MEDIA_TYPE);
        let image = read_oci_layout(dir.path()).unwrap();
        assert!(
            check_exported_platforms(&requested(&["linux/amd64", "linux/arm64"]), &image).is_err()
        );
        check_exported_platforms(&requested(&["linux/arm64"]), &image).unwrap();
        check_exported_platforms(&[], &image).unwrap();
    }

    // --- context URLs ---

    #[test]
    fn context_download_url_format() {
        let url = context_download_url("http", 9117, "sha256:abc123");
        assert_eq!(
            url,
            "http://localhost:9117/v2/_buildcontext/blobs/sha256:abc123"
        );
    }

    #[test]
    fn context_upload_url_targets_the_registry_port() {
        let url = context_upload_url("http", 5050, "sha256:abc123");
        assert_eq!(
            url,
            "http://localhost:5050/v2/_buildcontext/blobs/uploads/?digest=sha256:abc123"
        );
    }

    /// O2: every context URL was hardcoded `http://`, so against a TLS
    /// registry a delegated build simply failed — and where plaintext did
    /// reach a listener, the context (the caller's source tree) crossed the
    /// network in clear.
    #[test]
    fn context_urls_follow_the_registrys_scheme() {
        assert!(
            context_download_url("https", 5050, "sha256:abc")
                .starts_with("https://localhost:5050/")
        );
        assert!(
            context_upload_url("https", 5050, "sha256:abc").starts_with("https://localhost:5050/")
        );
        assert!(
            context_download_url_at("https", "10.0.1.5:5050", "sha256:abc")
                .starts_with("https://10.0.1.5:5050/")
        );
        assert!(
            context_upload_url_at("https", "10.0.1.5:5050", "sha256:abc")
                .starts_with("https://10.0.1.5:5050/")
        );
    }

    #[test]
    fn cli_upload_uses_the_declared_registry_forward_without_an_explicit_port() {
        assert_eq!(
            cli_context_upload_url("https", None, Some("https://127.0.0.1:15050/"), "sha256:ab"),
            "https://127.0.0.1:15050/v2/_buildcontext/blobs/uploads/?digest=sha256:ab"
        );
    }

    #[test]
    fn cli_upload_prefers_an_explicit_registry_port_over_the_forward() {
        assert_eq!(
            cli_context_upload_url("https", Some(5051), Some("https://127.0.0.1:15050"), "d"),
            "https://localhost:5051/v2/_buildcontext/blobs/uploads/?digest=d"
        );
    }

    #[test]
    fn cli_upload_defaults_to_the_local_registry_port() {
        assert_eq!(
            cli_context_upload_url("http", None, None, "d"),
            "http://localhost:5050/v2/_buildcontext/blobs/uploads/?digest=d"
        );
    }

    // --- OCI layout upload (B1) ---

    #[test]
    fn oci_upload_urls_target_the_local_registry() {
        assert_eq!(
            oci_blob_upload_url("http", 5050, "team-a/api", "sha256:abc"),
            "http://localhost:5050/v2/team-a/api/blobs/uploads/?digest=sha256:abc"
        );
        assert_eq!(
            oci_manifest_put_url("https", 5050, "myapp", "v1"),
            "https://localhost:5050/v2/myapp/manifests/v1"
        );
    }

    #[test]
    fn parse_oci_index_reads_the_top_manifest() {
        let index = br#"{
            "schemaVersion": 2,
            "manifests": [
                {
                    "mediaType": "application/vnd.oci.image.index.v1+json",
                    "digest": "sha256:1111111111111111111111111111111111111111111111111111111111111111",
                    "size": 42
                }
            ]
        }"#;
        let top = parse_oci_index(index).unwrap();
        assert_eq!(
            top.digest,
            "sha256:1111111111111111111111111111111111111111111111111111111111111111"
        );
        assert_eq!(
            top.media_type.as_deref(),
            Some("application/vnd.oci.image.index.v1+json")
        );
    }

    #[test]
    fn parse_oci_index_rejects_an_empty_layout() {
        let index = br#"{ "schemaVersion": 2, "manifests": [] }"#;
        assert!(matches!(
            parse_oci_index(index),
            Err(BuildError::PushFailed { .. })
        ));
    }

    // --- namespace scoping ---

    #[test]
    fn namespace_scope_allows_matching_prefix() {
        let spec = BuildSpec {
            context: PathBuf::from("."),
            dockerfile: "Dockerfile".into(),
            destination: "pickle://production/myapp:v1".into(),
            args: BTreeMap::new(),
            namespace: Some("production".into()),
            platform: vec![],
        };
        let namespaces = vec!["production".to_string(), "staging".to_string()];
        assert!(check_namespace_scope(&spec, &namespaces).is_ok());
    }

    #[test]
    fn namespace_scope_rejects_mismatched_prefix() {
        let spec = BuildSpec {
            context: PathBuf::from("."),
            dockerfile: "Dockerfile".into(),
            destination: "pickle://staging/myapp:v1".into(),
            args: BTreeMap::new(),
            namespace: Some("production".into()),
            platform: vec![],
        };
        let namespaces = vec!["production".to_string(), "staging".to_string()];
        assert!(matches!(
            check_namespace_scope(&spec, &namespaces),
            Err(BuildError::InvalidDestination(_))
        ));
    }

    #[test]
    fn namespace_scope_rejects_a_destination_namespace_that_does_not_exist() {
        let spec = spec_with_destination("pickle://ghost/myapp:v1");
        let namespaces = vec!["production".to_string()];
        assert!(matches!(
            check_namespace_scope(&spec, &namespaces),
            Err(BuildError::UnknownNamespace { .. })
        ));
    }

    #[test]
    fn namespace_scope_rejects_a_bare_destination_in_a_namespace() {
        let mut spec = spec_with_destination("pickle://myapp:v1");
        spec.namespace = Some("production".into());
        let namespaces = vec!["production".to_string()];
        assert!(check_namespace_scope(&spec, &namespaces).is_err());
    }

    // --- destination scope / push authorisation (Phase 16 B) ---

    #[test]
    fn destination_repository_is_the_destination_name_without_its_tag() {
        let spec = spec_with_destination("pickle://team-b/api:v1");
        assert_eq!(destination_repository(&spec).unwrap(), "team-b/api");
        let spec = spec_with_destination("pickle://victim-app:v1");
        assert_eq!(destination_repository(&spec).unwrap(), "victim-app");
    }

    fn deployer(namespaces: Option<Vec<String>>) -> crate::sesame::auth::AuthContext {
        crate::sesame::auth::AuthContext {
            token_name: "ci".into(),
            principal_id: "ci-1".into(),
            role: crate::sesame::types::ApiRole::Deployer,
            kind: crate::sesame::types::TokenKind::Human,
            granted_role: crate::sesame::types::ApiRole::Deployer,
            scoped_apps: None,
            scoped_namespaces: namespaces,
        }
    }

    fn may_build(ctx: &crate::sesame::auth::AuthContext, destination: &str) -> bool {
        use crate::pickle::registry_auth::{RepositoryAccess, check_repository_scope};
        let repository = destination_repository(&spec_with_destination(destination)).unwrap();
        check_repository_scope(Some(ctx), &repository, RepositoryAccess::WriteManifest).is_ok()
    }

    #[test]
    fn scoped_token_cannot_push_across_namespaces_or_to_bare_names() {
        // A Deployer scoped to `team-a` only. `spec_with_destination` leaves the
        // build's own `namespace` field None, so this proves the gate reads the
        // destination, not a self-declared field.
        let ctx = deployer(Some(vec!["team-a".into()]));
        assert!(!may_build(&ctx, "pickle://team-b/api:v1"));
        // A bare name names no namespace, so no scoped token may build it.
        assert!(!may_build(&ctx, "pickle://victim:v1"));
        assert!(may_build(&ctx, "pickle://team-a/api:v1"));
    }

    /// A build and a `docker push` meet one rule: a bare name used to count
    /// as `default` here while the registry refused it outright.
    #[test]
    fn a_default_scoped_token_must_name_the_default_namespace() {
        let ctx = deployer(Some(vec!["default".into()]));
        assert!(!may_build(&ctx, "pickle://web:v1"));
        assert!(may_build(&ctx, "pickle://default/web:v1"));
    }

    #[test]
    fn unscoped_token_pushes_anywhere() {
        let ctx = deployer(None);
        assert!(may_build(&ctx, "pickle://anything/api:v1"));
        assert!(may_build(&ctx, "pickle://bare:v1"));
    }

    // --- multi-platform ---

    #[test]
    fn buildah_multi_platform_uses_manifest_flag() {
        let spec = spec_with_destination("pickle://app:v1");
        let job = execute_build(&spec, "sha256:abc", None).unwrap();
        assert!(job.build_cmd.contains(&"--manifest".to_string()));
        assert!(job.build_cmd.contains(&"--platform".to_string()));
        assert!(job.build_cmd.iter().any(|a| a == "linux/amd64,linux/arm64"));
        assert!(!job.build_cmd.contains(&"-t".to_string()));
    }

    #[test]
    fn buildah_single_platform_uses_tag_flag() {
        let spec = BuildSpec {
            context: PathBuf::from("."),
            dockerfile: "Dockerfile".into(),
            destination: "pickle://app:v1".into(),
            args: BTreeMap::new(),
            namespace: None,
            platform: vec!["linux/amd64".into()],
        };
        let job = execute_build(&spec, "sha256:abc", None).unwrap();
        assert!(job.build_cmd.contains(&"-t".to_string()));
        assert!(job.build_cmd.contains(&"--platform".to_string()));
        assert!(job.build_cmd.iter().any(|a| a == "linux/amd64"));
        assert!(!job.build_cmd.contains(&"--manifest".to_string()));
    }

    // --- helpers ---

    #[test]
    fn build_args_to_env_formats_correctly() {
        let mut args = BTreeMap::new();
        args.insert("VERSION".to_string(), "1.78".to_string());
        args.insert("FEATURES".to_string(), "ebpf".to_string());
        let spec = spec_with_args(args);
        let env = build_args_to_env(&spec);
        assert_eq!(env.len(), 2);
        assert!(env.contains(&"BUILD_ARG_FEATURES=ebpf".to_string()));
        assert!(env.contains(&"BUILD_ARG_VERSION=1.78".to_string()));
    }

    // --- dockerfile confinement (JOB6) ---

    #[test]
    fn dockerfile_path_accepts_plain_relative_paths() {
        assert!(validate_dockerfile_path("Dockerfile").is_ok());
        assert!(validate_dockerfile_path("docker/Dockerfile.prod").is_ok());
        assert!(validate_dockerfile_path("./Dockerfile").is_ok());
    }

    #[test]
    fn dockerfile_path_rejects_traversal_and_absolute() {
        for bad in ["../../outside", "a/../../b", "/etc/passwd", ""] {
            assert!(
                matches!(
                    validate_dockerfile_path(bad),
                    Err(BuildError::DockerfileOutsideContext { .. })
                ),
                "dockerfile {bad:?} should be rejected"
            );
        }
    }

    #[test]
    fn validate_build_rejects_a_traversal_dockerfile() {
        let mut spec = spec_with_destination("pickle://app:v1");
        spec.dockerfile = "../../outside".into();
        assert!(matches!(
            validate_build(&spec),
            Err(BuildError::DockerfileOutsideContext { .. })
        ));
    }

    #[test]
    fn confine_dockerfile_accepts_a_file_inside_the_context() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("Dockerfile"), "FROM scratch\n").unwrap();
        let resolved = confine_dockerfile(dir.path(), "Dockerfile").unwrap();
        assert!(resolved.starts_with(dir.path().canonicalize().unwrap()));
    }

    #[cfg(unix)]
    #[test]
    fn confine_dockerfile_rejects_a_symlink_escape() {
        // A symlinked directory inside the context pointing outside it:
        // the component check passes, canonicalisation catches it.
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("Dockerfile"), "FROM scratch\n").unwrap();
        let dir = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), dir.path().join("sub")).unwrap();
        assert!(matches!(
            confine_dockerfile(dir.path(), "sub/Dockerfile"),
            Err(BuildError::DockerfileOutsideContext { .. })
        ));
    }

    // --- bounded, sandboxed extraction (JOB6) ---

    /// Build an in-memory tar of (path, mode, content) regular files.
    fn tar_of(files: &[(&str, u32, &[u8])]) -> Vec<u8> {
        let mut archive = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut archive);
            for (path, mode, content) in files {
                let mut header = tar::Header::new_gnu();
                header.set_size(content.len() as u64);
                header.set_mode(*mode);
                header.set_cksum();
                builder.append_data(&mut header, path, *content).unwrap();
            }
            builder.finish().unwrap();
        }
        archive
    }

    #[test]
    fn unpack_context_extracts_files_and_dirs() {
        let tar = tar_of(&[
            ("Dockerfile", 0o644, b"FROM scratch\n"),
            ("src/main.py", 0o644, b"print('hi')\n"),
        ]);
        let dest = tempfile::tempdir().unwrap();
        unpack_context(tar.as_slice(), dest.path(), 1024 * 1024).unwrap();
        assert!(dest.path().join("Dockerfile").is_file());
        assert!(dest.path().join("src/main.py").is_file());
    }

    #[test]
    fn unpack_context_rejects_parent_traversal_entries() {
        // tar::Builder refuses `..` in set_path, so write the raw GNU
        // header name bytes the way an attacker's tar writer would.
        let mut tar = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut tar);
            let content = b"pwned";
            let mut header = tar::Header::new_gnu();
            header.set_size(content.len() as u64);
            header.set_mode(0o644);
            header.set_entry_type(tar::EntryType::Regular);
            let name = b"../evil";
            header.as_gnu_mut().unwrap().name[..name.len()].copy_from_slice(name);
            header.set_cksum();
            builder.append(&header, &content[..]).unwrap();
            builder.finish().unwrap();
        }
        let dest = tempfile::tempdir().unwrap();
        assert!(matches!(
            unpack_context(tar.as_slice(), dest.path(), 1024 * 1024),
            Err(BuildError::UnsafeContextEntry { .. })
        ));
        assert!(!dest.path().parent().unwrap().join("evil").exists());
    }

    #[test]
    fn unpack_context_rejects_symlink_entries() {
        let mut archive = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut archive);
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(tar::EntryType::Symlink);
            header.set_size(0);
            header.set_cksum();
            builder
                .append_link(&mut header, "link", "/etc/passwd")
                .unwrap();
            builder.finish().unwrap();
        }
        let dest = tempfile::tempdir().unwrap();
        assert!(matches!(
            unpack_context(archive.as_slice(), dest.path(), 1024 * 1024),
            Err(BuildError::UnsafeContextEntry { .. })
        ));
    }

    /// Absolute paths and hard links are refused too, and an entry under
    /// a name that would need a link to escape never gets one: nothing
    /// lands outside `dest`.
    #[test]
    fn unpack_context_rejects_absolute_paths_and_hard_links() {
        let tmp = tempfile::tempdir().unwrap();
        let outside = tmp.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("secret"), "host").unwrap();
        let absolute = format!("{}/absolute", outside.display());
        let secret = format!("{}/secret", outside.display());
        let cases: [(tar::EntryType, &str, &str); 4] = [
            (tar::EntryType::Regular, &absolute, ""),
            (tar::EntryType::Link, "hard", &secret),
            (tar::EntryType::Link, "hard", "../outside/secret"),
            (tar::EntryType::Regular, "a/../../outside/nested", ""),
        ];
        for (kind, name, target) in cases {
            let mut archive = Vec::new();
            {
                let mut builder = tar::Builder::new(&mut archive);
                let mut header = tar::Header::new_gnu();
                header.set_entry_type(kind);
                header.set_size(1);
                header.set_mode(0o644);
                let gnu = header.as_gnu_mut().unwrap();
                gnu.name[..name.len()].copy_from_slice(name.as_bytes());
                gnu.linkname[..target.len()].copy_from_slice(target.as_bytes());
                header.set_cksum();
                builder.append(&header, &b"x"[..]).unwrap();
                builder.finish().unwrap();
            }
            let dest = tmp.path().join("dest");
            assert!(
                matches!(
                    unpack_context(archive.as_slice(), &dest, 1024 * 1024),
                    Err(BuildError::UnsafeContextEntry { .. })
                ),
                "{name}"
            );
            let names: Vec<_> = std::fs::read_dir(&outside).unwrap().collect();
            assert_eq!(names.len(), 1, "{name} wrote outside dest");
            assert_eq!(
                std::fs::read_to_string(outside.join("secret")).unwrap(),
                "host"
            );
        }
    }

    #[test]
    fn unpack_context_stops_at_the_byte_cap() {
        let big = vec![0u8; 8 * 1024];
        let tar = tar_of(&[("a", 0o644, &big), ("b", 0o644, &big)]);
        let dest = tempfile::tempdir().unwrap();
        assert!(matches!(
            unpack_context(tar.as_slice(), dest.path(), 10 * 1024),
            Err(BuildError::ContextTooLarge { .. })
        ));
    }

    #[test]
    fn unpack_context_stops_at_the_entry_cap() {
        let mut archive = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut archive);
            // Every entry counts towards the cap, whatever it creates. The
            // same directory repeated keeps the real cap without creating
            // 65,537 files, which took over half a minute on APFS.
            for _ in 0..=MAX_CONTEXT_ENTRIES {
                let mut header = tar::Header::new_gnu();
                header.set_entry_type(tar::EntryType::Directory);
                header.set_size(0);
                header.set_mode(0o755);
                header.set_cksum();
                builder.append_data(&mut header, "d", &b""[..]).unwrap();
            }
            builder.finish().unwrap();
        }
        let dest = tempfile::tempdir().unwrap();
        assert!(matches!(
            unpack_context(archive.as_slice(), dest.path(), u64::MAX),
            Err(BuildError::ContextTooManyEntries { .. })
        ));
    }

    #[cfg(unix)]
    #[test]
    fn unpack_context_strips_setuid_and_setgid_bits() {
        use std::os::unix::fs::PermissionsExt;
        let tar = tar_of(&[("tool", 0o6755, b"#!/bin/sh\n")]);
        let dest = tempfile::tempdir().unwrap();
        unpack_context(tar.as_slice(), dest.path(), 1024 * 1024).unwrap();
        let mode = std::fs::metadata(dest.path().join("tool"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o7000, 0, "setuid/setgid/sticky bits must be gone");
        assert_eq!(mode & 0o777, 0o755);
    }

    #[test]
    fn context_download_url_at_targets_the_given_node() {
        let url = context_download_url_at("http", "10.0.0.7:5050", "sha256:abc");
        assert_eq!(
            url,
            "http://10.0.0.7:5050/v2/_buildcontext/blobs/sha256:abc"
        );
    }

    #[test]
    fn resolve_dockerfile_joins_context_and_name() {
        let spec = BuildSpec {
            context: PathBuf::from("/src/myapp"),
            dockerfile: "Dockerfile.prod".into(),
            destination: "pickle://app:v1".into(),
            args: BTreeMap::new(),
            namespace: None,
            platform: vec![],
        };
        assert_eq!(
            resolve_dockerfile(&spec),
            Path::new("/src/myapp/Dockerfile.prod")
        );
    }
}
