//! Data types for the Pickle image registry.
//!
//! Defines digests, manifests, layer descriptors, and all the types
//! that flow through Raft for manifest catalog and layer location tracking.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

// ---------------------------------------------------------------------------
// Digest
// ---------------------------------------------------------------------------

/// A content-addressed digest in the format `algorithm:hex`.
///
/// Only `sha256` is supported. The digest uniquely identifies a blob
/// (layer or config) in the content-addressed store.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Digest(pub String);

impl Digest {
    /// Create a new digest, validating the format.
    pub fn new(s: &str) -> Result<Self, PickleError> {
        Self::validate(s)?;
        Ok(Self(s.to_string()))
    }

    /// Create a digest from a known-good string (e.g. computed SHA-256).
    pub fn from_sha256_hex(hex: &str) -> Self {
        Self(format!("sha256:{hex}"))
    }

    /// Validate the digest format.
    fn validate(s: &str) -> Result<(), PickleError> {
        let Some((algo, hex)) = s.split_once(':') else {
            return Err(PickleError::InvalidDigest(format!(
                "missing algorithm prefix: {s}"
            )));
        };
        if algo != "sha256" {
            return Err(PickleError::InvalidDigest(format!(
                "unsupported algorithm: {algo} (only sha256 is supported)"
            )));
        }
        if hex.len() != 64 {
            return Err(PickleError::InvalidDigest(format!(
                "sha256 hex must be 64 chars, got {}",
                hex.len()
            )));
        }
        if !hex.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err(PickleError::InvalidDigest(format!(
                "invalid hex characters in digest: {hex}"
            )));
        }
        Ok(())
    }

    /// Returns the hex part of the digest (after the `sha256:` prefix).
    pub fn hex(&self) -> &str {
        self.0.strip_prefix("sha256:").unwrap_or(&self.0)
    }

    /// Returns the full digest string including algorithm prefix.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Digest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Show abbreviated form for display
        let hex = self.hex();
        if hex.len() > 12 {
            write!(f, "sha256:{}...", &hex[..12])
        } else {
            write!(f, "{}", self.0)
        }
    }
}

// ---------------------------------------------------------------------------
// Layer descriptor
// ---------------------------------------------------------------------------

/// Describes a single layer or config blob in an image manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LayerDescriptor {
    /// Content-addressed digest of the blob.
    pub digest: Digest,
    /// Size in bytes.
    pub size: u64,
    /// OCI media type (e.g. `application/vnd.oci.image.layer.v1.tar+gzip`).
    pub media_type: String,
    /// For a platform manifest listed by an image index, the platform the
    /// index says it is for (`os/architecture`, plus `/variant` when given).
    /// `None` for configs, layers, and index entries that name no platform.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform: Option<String>,
}

// ---------------------------------------------------------------------------
// Image manifest
// ---------------------------------------------------------------------------

/// An OCI image manifest stored in the Pickle registry.
///
/// This is the Raft-persisted representation. It tracks which tags
/// point to this manifest and when it was pushed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ImageManifest {
    /// Content-addressed digest of the manifest itself.
    pub digest: Digest,
    /// The config blob descriptor.
    pub config: LayerDescriptor,
    /// Layer blob descriptors, in order.
    pub layers: Vec<LayerDescriptor>,
    /// Repository name (e.g. `myapp` or `team/myapp`).
    pub repository: String,
    /// Tags pointing to this manifest (e.g. `{"latest", "v1.2.3"}`).
    pub tags: BTreeSet<String>,
    /// Total size in bytes (config + all layers).
    pub total_size: u64,
    /// When this manifest was first pushed.
    pub pushed_at: SystemTime,
    /// Raft node ID of the node that pushed this manifest.
    pub pushed_by: u64,
    /// Image signature, if signed. Attached after push via `AttachSignature`.
    #[serde(default)]
    pub signature: Option<ImageSignature>,
}

impl ImageManifest {
    /// All digests referenced by this manifest (config + layers).
    ///
    /// These are the blobs needed to *run* the image. For everything a
    /// catalogued tag pins in the blob store — including the manifest's
    /// own raw bytes — use [`Self::referenced_digests`].
    pub fn all_digests(&self) -> Vec<&Digest> {
        let mut digests = vec![&self.config.digest];
        for layer in &self.layers {
            digests.push(&layer.digest);
        }
        digests
    }

    /// Every digest this catalogue entry pins in the blob store: the
    /// manifest's own blob, then the config and layers (deduplicated —
    /// an index entry's config descriptor points back at the index
    /// blob itself).
    ///
    /// Holder tracking, replication, GC reachability and peer pulls
    /// must all agree on this set. The manifest blob used to be left
    /// out (REG1): GC would sweep it as an orphan after the grace
    /// window and the catalogue would point at a 404.
    pub fn referenced_digests(&self) -> Vec<&Digest> {
        let mut digests = vec![&self.digest];
        for digest in self.all_digests() {
            if !digests.contains(&digest) {
                digests.push(digest);
            }
        }
        digests
    }

    /// Whether this entry is an image index (a multi-platform image) rather
    /// than one platform's image. The registry records an index with its own
    /// blob as the config descriptor and its platform manifests as "layers",
    /// so it can't be unpacked as it stands: a pull first picks a platform.
    pub fn is_index(&self) -> bool {
        self.config.digest == self.digest
    }
}

// ---------------------------------------------------------------------------
// Raft commands for Pickle
// ---------------------------------------------------------------------------

/// Commit a manifest to the Raft catalog.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ManifestCommit {
    /// GC generation observed while verifying the publishing node's local blobs.
    /// Cluster publication refuses if collection advanced any declared holder.
    pub observed_gc_generation: u64,
    /// The manifest to store.
    pub manifest: ImageManifest,
    /// Tag to associate with this manifest (e.g. `"latest"`).
    pub tag: String,
    /// Nodes that hold all layers after replication.
    pub holder_nodes: BTreeSet<u64>,
}

/// Evidence that one storage node verified an existing image under its GC guard.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ImageCopyConfirmation {
    /// Exact repository whose committed metadata supplies the dependency list.
    pub repository: String,
    /// Immutable image identity; never a mutable tag.
    pub manifest_digest: Digest,
    /// Authenticated storage node confirming only its own bytes.
    pub node_id: u64,
    /// Exact active owner for a disposable repository.
    pub lease_id: Option<String>,
    /// Generation observed before verification, fenced again at Raft application.
    pub observed_gc_generation: u64,
    /// Lease observation time. A standalone node uses its own clock; in a
    /// cluster the leader overwrites it with its own before proposing.
    pub observed_at_unix_ms: u64,
}

/// Update which nodes hold copies of specific layers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UpdateLayerLocations {
    /// Layer digest → set of node IDs that hold it.
    pub updates: Vec<(Digest, BTreeSet<u64>)>,
}

/// Report that a node has deleted layers during GC.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GcReport {
    /// The node that ran GC.
    pub node_id: u64,
    /// Layer digests that were deleted from this node.
    pub deleted_layers: Vec<Digest>,
}

/// Delete a tag from the manifest catalog.
///
/// The manifest it pointed at stays in the catalogue, untagged, until
/// [`ExpireManifest`] removes it after the retention window.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeleteTag {
    /// Repository name.
    pub repository: String,
    /// Tag to delete.
    pub tag: String,
    /// When the tag was deleted, in Unix milliseconds. Carried in the Raft
    /// entry (the leader stamps it) so every replica records the same
    /// untagging time.
    pub deleted_at_unix_ms: u64,
}

/// Remove one untagged manifest from the catalogue once it has been
/// untagged for longer than `[images] gc_retain_days`.
///
/// The leader proposes it; the state machine rechecks everything at apply
/// time, so a manifest tagged again, or pinned by an app or job, survives.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExpireManifest {
    /// Repository holding the manifest.
    pub repository: String,
    /// The manifest's content digest.
    pub digest: Digest,
    /// The untagging time the leader saw when it planned expiry. Apply
    /// refuses if the manifest was tagged or untagged again since.
    pub untagged_at_unix_ms: u64,
}

/// Untag one tag that tag retention (`[images] keep_tags`) found beyond the
/// newest N of its repository (#2539).
///
/// The leader plans it; the state machine rechecks at apply time, so a tag
/// pushed again, pinned since, or back among the newest N survives. Like a
/// [`DeleteTag`], it only untags: the image stays pullable by digest until
/// [`ExpireManifest`] removes it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PruneTag {
    /// Repository holding the tag.
    pub repository: String,
    /// The tag to remove.
    pub tag: String,
    /// When the tag was pushed, as the leader saw it. Apply refuses if the
    /// tag has been pushed again since.
    pub tagged_at_unix_ms: u64,
    /// How many of the repository's newest tags retention keeps. Apply
    /// refuses if this tag is now among them.
    pub keep: std::num::NonZeroU32,
    /// When the leader planned it, in Unix milliseconds: the image's
    /// untagging time if this was its last tag.
    pub pruned_at_unix_ms: u64,
}

/// What tag retention must leave alone: the tags apps, jobs and rollback
/// targets name, and the digests they, or an active upgrade, pin.
#[derive(Debug, Clone, Default)]
pub struct TagPins {
    /// `repository:tag`, for every repository suffix of every image name, so
    /// `node1:5050/team/web:v1` pins `team/web:v1` and `web:v1`.
    tags: std::collections::HashSet<String>,
    /// Digests no tag whose image references one may lose.
    digests: std::collections::HashSet<String>,
}

impl TagPins {
    /// Pin what an image reference names: its tag (`latest` when it names
    /// none) and, for `name@sha256:…`, its digest.
    ///
    /// A registry host isn't told apart from a repository component, so
    /// every suffix of the name is pinned. That keeps a tag or two more
    /// than it must, never fewer.
    pub fn pin_image(&mut self, image: &str) {
        let (name, digest) = image.rsplit_once('@').unwrap_or((image, ""));
        if is_digest_tag(digest) {
            self.digests.insert(digest.to_string());
        }
        let last_slash = name.rfind('/').map_or(0, |index| index + 1);
        let (path, tag) = match name[last_slash..].rsplit_once(':') {
            Some((_, tag)) => (&name[..name.len() - tag.len() - 1], tag),
            None => (name, "latest"),
        };
        let mut suffix = path;
        loop {
            self.tags.insert(tag_key(suffix, tag));
            let Some((_, rest)) = suffix.split_once('/') else {
                break;
            };
            suffix = rest;
        }
    }

    /// Pin a blob digest: an image that references it keeps its tags.
    pub fn pin_digest(&mut self, digest: &str) {
        self.digests.insert(digest.to_string());
    }

    /// Whether some image reference names this tag.
    pub fn pins_tag(&self, repository: &str, tag: &str) -> bool {
        self.tags.contains(&tag_key(repository, tag))
    }

    /// Whether this tag must stay: it's named, or its image (or anything
    /// the image references) is pinned by digest.
    fn pins(&self, repository: &str, tag: &str, image: Option<&ImageManifest>) -> bool {
        self.pins_tag(repository, tag)
            || image.is_some_and(|image| {
                image
                    .referenced_digests()
                    .into_iter()
                    .any(|digest| self.digests.contains(digest.as_str()))
            })
    }
}

/// One tag: the image it names and when it was last pushed (#2539).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TagRecord {
    /// The manifest digest the tag points at.
    pub digest: String,
    /// When this tag was last pushed, in Unix milliseconds. Tag retention
    /// keeps the newest by this, not by when the image itself arrived.
    pub tagged_at_unix_ms: u64,
}

/// Longest repository name the OCI distribution spec allows.
const MAX_REPOSITORY_NAME: usize = 255;
/// Longest tag the OCI distribution spec allows.
const MAX_TAG: usize = 128;

/// Whether `name` is a repository name the registry stores (#2413).
///
/// That is the OCI distribution grammar: one or more `/`-separated
/// components, each lowercase letters and digits joined by single `.`, `_`,
/// `__` or runs of `-`, at most 255 bytes in all. Two kinds of name the
/// cluster makes itself pass as well: the build-context scratch repository
/// `_buildcontext`, and pull-through cache copies under `cache/`, whose
/// upstream host segment may carry a port (`cache/localhost:5000/app`).
/// Clients can't write either (the cache prefix is reserved, and the scratch
/// repository takes bare blobs only).
pub fn valid_repository_name(name: &str) -> bool {
    if name == crate::pickle::build::BUILD_CONTEXT_REPOSITORY {
        return true;
    }
    if name.len() > MAX_REPOSITORY_NAME {
        return false;
    }
    if let Some(upstream) = name.strip_prefix("cache/") {
        return upstream.split('/').all(|segment| {
            !segment.is_empty()
                && segment != "."
                && segment != ".."
                && segment.bytes().all(|byte| {
                    byte.is_ascii_lowercase()
                        || byte.is_ascii_digit()
                        || matches!(byte, b'.' | b'_' | b'-' | b':')
                })
        });
    }
    name.split('/').all(valid_name_component)
}

/// One path component: `[a-z0-9]+((\.|_|__|-+)[a-z0-9]+)*`, checked by hand
/// so the registry needs no regular-expression engine.
fn valid_name_component(component: &str) -> bool {
    let alphanumeric = |byte: &u8| byte.is_ascii_lowercase() || byte.is_ascii_digit();
    let bytes = component.as_bytes();
    let mut index = 0;
    loop {
        // A run of letters and digits, which must not be empty.
        let run_start = index;
        while bytes.get(index).is_some_and(alphanumeric) {
            index += 1;
        }
        if index == run_start {
            return false;
        }
        // Then the end, or one separator followed by another run.
        match bytes.get(index) {
            None => return true,
            Some(b'.') => index += 1,
            Some(b'_') => {
                index += 1;
                if bytes.get(index) == Some(&b'_') {
                    index += 1;
                }
            }
            Some(b'-') => {
                while bytes.get(index) == Some(&b'-') {
                    index += 1;
                }
            }
            Some(_) => return false,
        }
    }
}

/// Whether `tag` is an OCI tag (#2413): a letter, digit or `_`, then up to
/// 127 letters, digits, `_`, `.` or `-`. A tag can never hold a `:`, so the
/// catalogue's `repository:tag` key always splits one way.
pub fn valid_tag(tag: &str) -> bool {
    let mut bytes = tag.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    tag.len() <= MAX_TAG
        && (first.is_ascii_alphanumeric() || first == b'_')
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-'))
}

/// Whether `reference` may sit in a manifest's tag position: a tag, or a
/// digest for a push or pull by digest.
pub fn valid_reference(reference: &str) -> bool {
    valid_tag(reference) || Digest::new(reference).is_ok()
}

/// Whether a catalogue "tag" is really a digest. Pushing by digest
/// (`PUT /v2/<name>/manifests/sha256:…`) records the digest in the tag
/// position, and a platform manifest of a multi-platform image only ever
/// has one of these. Such a manifest counts as untagged.
pub fn is_digest_tag(tag: &str) -> bool {
    tag.starts_with("sha256:")
}

/// The digest an image reference pins, if any: `web:v1@sha256:…` and
/// `localhost:5050/web@sha256:…` both pin `sha256:…`; `web:v1` pins nothing.
pub fn image_pin_digest(image: &str) -> Option<&str> {
    image
        .rsplit_once('@')
        .map(|(_, digest)| digest)
        .filter(|digest| is_digest_tag(digest))
}

/// Unix milliseconds for a time, zero before the epoch.
pub fn unix_millis(time: SystemTime) -> u64 {
    time.duration_since(SystemTime::UNIX_EPOCH)
        .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// Whether a manifest carries at least one real (non-digest) tag.
fn has_real_tag(manifest: &ImageManifest) -> bool {
    manifest.tags.iter().any(|tag| !is_digest_tag(tag))
}

/// The key of a manifest row and of its untagging time: `repository@digest`.
/// `@` can't appear in a repository name, so the rows of one repository sort
/// next to each other and a range scan finds them.
fn manifest_key(repository: &str, digest: &str) -> String {
    format!("{repository}@{digest}")
}

/// The key of a tag: `repository:tag`. `:` can't appear in a repository name.
fn tag_key(repository: &str, tag: &str) -> String {
    format!("{repository}:{tag}")
}

/// The entries of `map` whose keys start with `prefix`, found by a range
/// scan: a `BTreeMap` keeps its keys sorted, so they sit next to each other.
fn with_prefix<'a, V>(
    map: &'a BTreeMap<String, V>,
    prefix: &'a str,
) -> impl Iterator<Item = (&'a String, &'a V)> + 'a {
    map.range::<str, _>((
        std::ops::Bound::Included(prefix),
        std::ops::Bound::Unbounded,
    ))
    .take_while(move |(key, _)| key.starts_with(prefix))
}

// ---------------------------------------------------------------------------
// Manifest catalog (part of DesiredState)
// ---------------------------------------------------------------------------

/// Public image-list entry, excluding internal ownership and storage-node details.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImageSummary {
    /// Repository containing this manifest.
    pub repository: String,
    /// Exact content digest.
    pub digest: String,
    /// Current tags belonging to this repository copy.
    pub tags: BTreeSet<String>,
    /// Number of filesystem layers.
    pub layers: usize,
    /// Logical manifest content size in bytes. For a multi-platform image,
    /// the sum of its platforms' sizes.
    pub total_size: u64,
    /// For a multi-platform image (an image index), one entry per platform
    /// it offers, in index order. Empty for a single-platform image.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub platforms: Vec<PlatformSummary>,
}

/// One platform of a multi-platform image in an image listing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlatformSummary {
    /// `os/architecture` (plus `/variant`), or `unknown` when the index names
    /// no platform for this entry.
    pub platform: String,
    /// Digest of the platform's image manifest.
    pub digest: String,
    /// Number of filesystem layers in the platform's image.
    pub layers: usize,
    /// Logical size of the platform's image in bytes.
    pub total_size: u64,
}

/// The manifest catalog stored in Raft as part of DesiredState.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ManifestCatalog {
    /// Exact lease generation owning each reserved repository, even before a manifest.
    pub repository_owners: BTreeMap<String, String>,
    /// Per-repository manifest rows, keyed `repository@digest`. Identical
    /// content may have independent tags in several repositories.
    pub manifests: BTreeMap<String, ImageManifest>,
    /// Tags, keyed `"repository:tag"`. A push by digest records the digest
    /// as its tag.
    pub tags: BTreeMap<String, TagRecord>,
    /// Layer→holders mappings. Key is digest string, value is set of node IDs.
    pub layer_locations: BTreeMap<String, BTreeSet<u64>>,
    /// When each untagged manifest lost its last real tag, in Unix
    /// milliseconds, keyed `repository@digest`. Expiry counts
    /// `gc_retain_days` from here, not from the push.
    #[serde(default)]
    pub untagged_at: BTreeMap<String, u64>,
}

impl ManifestCatalog {
    /// Bind local storage to its exact lease before accepting any upload bytes.
    /// Existing unowned metadata cannot be adopted as proof of a fresh repository.
    pub fn claim_repository(
        &mut self,
        repository: &str,
        lease_id: &str,
    ) -> Result<(), PickleError> {
        if lease_id.is_empty()
            || !repository
                .split_once('/')
                .is_some_and(|(namespace, _)| namespace.starts_with("rbtest-"))
        {
            return Err(PickleError::LeaseDenied(
                "invalid repository lease identity".into(),
            ));
        }
        self.check_repository_owner(repository, lease_id)?;
        self.repository_owners
            .insert(repository.into(), lease_id.into());
        Ok(())
    }

    /// Refuse a different generation or metadata whose original owner is unknown.
    pub fn check_repository_owner(
        &self,
        repository: &str,
        lease_id: &str,
    ) -> Result<(), PickleError> {
        match self.repository_owners.get(repository) {
            Some(owner) if owner == lease_id => Ok(()),
            Some(_) => Err(PickleError::LeaseDenied(
                "repository belongs to another lease generation".into(),
            )),
            None if self.repository_manifests(repository).next().is_some()
                || !self.tags_for_repository(repository).is_empty() =>
            {
                Err(PickleError::LeaseDenied(
                    "repository metadata has no confirmed lease owner".into(),
                ))
            }
            None => Ok(()),
        }
    }

    /// Retire this exact generation; an already empty repository is an idempotent retry.
    pub fn retire_leased_repository(
        &mut self,
        repository: &str,
        lease_id: &str,
    ) -> Result<(), PickleError> {
        self.check_repository_owner(repository, lease_id)?;
        self.retire_repository(repository);
        Ok(())
    }

    /// Describe committed images without exposing internal ownership records.
    ///
    /// A multi-platform image is one row: the index, with its platforms
    /// listed under it. The platform manifests a push publishes by digest
    /// (so nodes can pull them) don't get rows of their own, unless someone
    /// gave one a real tag.
    pub fn images(&self) -> Vec<ImageSummary> {
        let platform_manifest = |repository: &str, digest: &str| {
            self.repository_manifests(repository).any(|manifest| {
                manifest.is_index()
                    && manifest
                        .layers
                        .iter()
                        .any(|entry| entry.digest.as_str() == digest)
            })
        };
        self.manifests
            .values()
            .filter(|manifest| {
                // Pushing by digest records the digest as the "tag".
                let only_digest_tags = manifest.tags.iter().all(|tag| tag.starts_with("sha256:"));
                !(only_digest_tags
                    && platform_manifest(&manifest.repository, manifest.digest.as_str()))
            })
            .map(|manifest| self.summarise(manifest.digest.as_str(), manifest))
            .collect()
    }

    fn summarise(&self, digest: &str, manifest: &ImageManifest) -> ImageSummary {
        let tags = manifest
            .tags
            .iter()
            .filter(|tag| !tag.starts_with("sha256:"))
            .cloned()
            .collect();
        if !manifest.is_index() {
            return ImageSummary {
                repository: manifest.repository.clone(),
                digest: digest.to_string(),
                tags,
                layers: manifest.layers.len(),
                total_size: manifest.total_size,
                platforms: Vec::new(),
            };
        }
        let platforms: Vec<PlatformSummary> = manifest
            .layers
            .iter()
            .map(|entry| {
                let image =
                    self.get_repository_manifest(&manifest.repository, entry.digest.as_str());
                PlatformSummary {
                    platform: entry
                        .platform
                        .clone()
                        .unwrap_or_else(|| "unknown".to_string()),
                    digest: entry.digest.as_str().to_string(),
                    layers: image.map_or(0, |image| image.layers.len()),
                    total_size: image.map_or(0, |image| image.total_size),
                }
            })
            .collect();
        ImageSummary {
            repository: manifest.repository.clone(),
            digest: digest.to_string(),
            tags,
            layers: 0,
            total_size: platforms.iter().map(|p| p.total_size).sum(),
            platforms,
        }
    }

    /// Project one repository without exposing unrelated manifests, tags or holders.
    pub fn repository_view(&self, repository: &str) -> Self {
        let tag_prefix = tag_key(repository, "");
        let manifest_prefix = manifest_key(repository, "");
        let mut view = Self {
            repository_owners: self
                .repository_owners
                .get_key_value(repository)
                .map(|(name, owner)| (name.clone(), owner.clone()))
                .into_iter()
                .collect(),
            manifests: with_prefix(&self.manifests, &manifest_prefix)
                .map(|(key, manifest)| (key.clone(), manifest.clone()))
                .collect(),
            tags: with_prefix(&self.tags, &tag_prefix)
                .map(|(key, record)| (key.clone(), record.clone()))
                .collect(),
            layer_locations: BTreeMap::new(),
            untagged_at: with_prefix(&self.untagged_at, &manifest_prefix)
                .map(|(key, at)| (key.clone(), *at))
                .collect(),
        };
        view.layer_locations = view
            .referenced_digest_set()
            .into_iter()
            .filter_map(|digest| {
                let holders = self.layer_locations.get(&digest)?.clone();
                Some((digest, holders))
            })
            .collect();
        view
    }

    /// One repository's manifest rows, found by a range scan of their keys.
    pub fn repository_manifests<'a>(
        &'a self,
        repository: &str,
    ) -> impl Iterator<Item = &'a ImageManifest> + 'a {
        let prefix = manifest_key(repository, "");
        // `with_prefix` borrows the prefix, so the iterator owns it here.
        self.manifests
            .range(prefix.clone()..)
            .take_while(move |(key, _)| key.starts_with(&prefix))
            .map(|(_, manifest)| manifest)
    }

    /// Look up shared content by digest, without selecting repository metadata.
    /// Repository-aware callers must use `get_repository_manifest` instead.
    pub fn get_manifest(&self, digest: &str) -> Option<&ImageManifest> {
        self.manifests
            .values()
            .find(|manifest| manifest.digest.as_str() == digest)
    }

    /// Look up one repository's manifest metadata for content with this digest.
    pub fn get_repository_manifest(
        &self,
        repository: &str,
        digest: &str,
    ) -> Option<&ImageManifest> {
        self.manifests.get(&manifest_key(repository, digest))
    }

    /// Look up a manifest by repository and tag.
    pub fn get_manifest_by_tag(&self, repository: &str, tag: &str) -> Option<&ImageManifest> {
        let record = self.tags.get(&tag_key(repository, tag))?;
        self.get_repository_manifest(repository, &record.digest)
    }

    /// Get all tags for a repository.
    pub fn tags_for_repository(&self, repository: &str) -> Vec<String> {
        let prefix = tag_key(repository, "");
        with_prefix(&self.tags, &prefix)
            .map(|(key, _)| key[prefix.len()..].to_string())
            .collect()
    }

    /// The recorded holders of a blob, without copying them, or `None` when
    /// the catalogue doesn't track it. A map lookup, so GC can ask about
    /// every local blob without scanning the table each time (#2427).
    pub fn holders(&self, digest: &str) -> Option<&BTreeSet<u64>> {
        self.layer_locations.get(digest)
    }

    /// Get the set of nodes holding a layer.
    pub fn layer_holders(&self, digest: &str) -> BTreeSet<u64> {
        self.holders(digest).cloned().unwrap_or_default()
    }

    /// Apply a ManifestCommit.
    pub fn apply_manifest_commit(&mut self, commit: &ManifestCommit) {
        // The API refuses these with NAME_INVALID or TAG_INVALID before they
        // reach Raft. Anything that arrives by another path is dropped the
        // same way on every replica, so it can never share a tag key with a
        // valid pair (#2413).
        if !valid_repository_name(&commit.manifest.repository) || !valid_reference(&commit.tag) {
            return;
        }
        let digest_str = commit.manifest.digest.0.clone();
        let repository = &commit.manifest.repository;

        // Signatures attest content, while tags and retirement belong to a
        // repository. A new repository copy preserves the content signature.
        let signature = commit.manifest.signature.clone().or_else(|| {
            self.get_manifest(&digest_str)
                .and_then(|manifest| manifest.signature.clone())
        });
        // The push time travels in the Raft entry, so every replica records
        // the same untagging time for a manifest that loses its last tag.
        let committed_at = unix_millis(commit.manifest.pushed_at);
        // A pull may already have verified and pinned the old digest. Moving
        // its tag must not discard the metadata needed to finish that pull:
        // the old manifest only loses the tag.
        let record = TagRecord {
            digest: digest_str.clone(),
            tagged_at_unix_ms: committed_at,
        };
        let previous = self.tags.insert(tag_key(repository, &commit.tag), record);
        if let Some(previous) = previous {
            let key = manifest_key(repository, &previous.digest);
            if let Some(manifest) = self.manifests.get_mut(&key)
                && manifest.tags.remove(&commit.tag)
                && !has_real_tag(manifest)
            {
                self.untagged_at.entry(key).or_insert(committed_at);
            }
        }

        let key = manifest_key(repository, &digest_str);
        match self.manifests.get_mut(&key) {
            Some(existing) => {
                existing.tags.insert(commit.tag.clone());
            }
            None => {
                let mut manifest = commit.manifest.clone();
                manifest.tags = BTreeSet::from([commit.tag.clone()]);
                manifest.signature = signature;
                self.manifests.insert(key.clone(), manifest);
            }
        }
        if is_digest_tag(&commit.tag) {
            // Pushed by digest only: untagged from the moment it arrives,
            // unless it already carries a real tag.
            let tagged = self
                .get_repository_manifest(&commit.manifest.repository, &digest_str)
                .is_some_and(has_real_tag);
            if !tagged {
                self.untagged_at.entry(key).or_insert(committed_at);
            }
        } else {
            self.untagged_at.remove(&key);
        }

        // Update holder locations for everything this tag pins — the
        // manifest's own blob included (REG1), or GC and the heal loop
        // treat it as an orphan.
        for layer in commit.manifest.referenced_digests() {
            self.layer_locations
                .entry(layer.0.clone())
                .or_default()
                .extend(commit.holder_nodes.iter().copied());
        }
    }

    /// Add one verified holder to an existing image without changing its tags.
    /// Returns false when the exact repository/digest no longer exists.
    pub fn add_manifest_holder(&mut self, repository: &str, digest: &Digest, node_id: u64) -> bool {
        let Some(manifest) = self.get_repository_manifest(repository, digest.as_str()) else {
            return false;
        };
        let digests: Vec<Digest> = manifest.referenced_digests().into_iter().cloned().collect();
        for digest in digests {
            self.layer_locations
                .entry(digest.0)
                .or_default()
                .insert(node_id);
        }
        true
    }

    /// Apply an UpdateLayerLocations.
    pub fn apply_update_locations(&mut self, update: &UpdateLayerLocations) {
        for (digest, nodes) in &update.updates {
            self.layer_locations.insert(digest.0.clone(), nodes.clone());
        }
    }

    /// Apply a GcReport, arbitrating which deletions are safe.
    ///
    /// The report is a *proposal*: the node nominates layers it wants
    /// to delete, and this method — running serialised inside the Raft
    /// apply loop — approves only deletions that leave at least one
    /// other holder. This closes the M2 race where two nodes each
    /// holding one of two copies both saw `holders.len() == 2` and
    /// both deleted, losing the layer entirely.
    ///
    /// Returns the approved digests; the proposing node physically
    /// deletes only those. Untracked layers (no holder entry) are
    /// approved as orphans.
    ///
    /// The recheck runs against the **full catalogue reference set**
    /// immediately before approval (REG7/D11), not only sole-copy: a
    /// digest that any catalogued manifest still references — its config,
    /// a layer, or the manifest blob itself — is never approved for
    /// deletion, even if the nominating node saw it as an orphan when it
    /// built the report. The nomination and the approval can be separated
    /// by a fresh push that re-referenced the blob; this is the last,
    /// serialised chance to refuse.
    pub fn apply_gc_report(&mut self, report: &GcReport) -> Vec<Digest> {
        // The set of every digest a catalogued manifest pins right now.
        let referenced = self.referenced_digest_set();

        let mut approved = Vec::new();
        for digest in &report.deleted_layers {
            // Last-moment reference recheck: a still-referenced blob is
            // never deleted, regardless of holder bookkeeping.
            if referenced.contains(digest.as_str()) {
                continue;
            }
            match self.layer_locations.get_mut(digest.as_str()) {
                Some(holders) => {
                    let others = holders.iter().filter(|&&n| n != report.node_id).count();
                    if others >= 1 {
                        // Approval may already have removed this holder before
                        // a failed deletion or crash. Reapprove its extra copy,
                        // while preserving the other advertised holder.
                        holders.remove(&report.node_id);
                        approved.push(digest.clone());
                    }
                    // Without another advertised holder, keep the layer.
                }
                None => {
                    // Orphan: not tracked in the catalog, nothing to lose.
                    approved.push(digest.clone());
                }
            }
        }
        approved
    }

    /// Every digest that a catalogued manifest currently pins in the blob
    /// store — each manifest's own blob, config and layers (REG7).
    ///
    /// Returns owned digest strings so the caller can borrow `self`
    /// mutably afterwards.
    pub fn referenced_digest_set(&self) -> std::collections::HashSet<String> {
        let mut set = std::collections::HashSet::new();
        for manifest in self.manifests.values() {
            for digest in manifest.referenced_digests() {
                set.insert(digest.0.clone());
            }
        }
        set
    }

    /// Remove all metadata for one retired repository, preserving shared content.
    /// The caller must establish workload retirement and fence every writer first.
    pub fn retire_repository(&mut self, repository: &str) {
        self.repository_owners.remove(repository);
        let candidates: std::collections::HashSet<_> = self
            .repository_manifests(repository)
            .flat_map(|manifest| {
                manifest
                    .referenced_digests()
                    .into_iter()
                    .map(|digest| digest.0.clone())
            })
            .collect();
        let manifest_prefix = manifest_key(repository, "");
        self.manifests
            .retain(|key, _| !key.starts_with(&manifest_prefix));
        let tag_prefix = tag_key(repository, "");
        self.tags.retain(|key, _| !key.starts_with(&tag_prefix));
        self.untagged_at
            .retain(|key, _| !key.starts_with(&manifest_prefix));
        let referenced = self.referenced_digest_set();
        // Otherwise the normal last-copy guard would preserve unreferenced test
        // bytes forever. This changes metadata only; blob GC still rechecks refs.
        self.layer_locations
            .retain(|digest, _| !candidates.contains(digest) || referenced.contains(digest));
    }

    /// Serialise the catalog to a JSON file crash-safely (REG5): write to
    /// a *unique* temp file, fsync its bytes, rename over the target, then
    /// fsync the parent directory so the rename itself is durable.
    ///
    /// A crash between the write and the rename leaves the old catalogue
    /// intact — never a torn half-written file that would then fail to load
    /// and orphan every stored blob. The temp name carries a random suffix
    /// so two concurrent persists can't share (and clobber) one temp path.
    ///
    /// Single-node mode has no Raft to remember the catalog, and even
    /// cluster nodes want their local holder view back after a restart.
    pub fn persist_to(&self, path: &std::path::Path) -> Result<(), PickleError> {
        // Compact: every push rewrites this file (#2427).
        let json = serde_json::to_vec(self)
            .map_err(|error| PickleError::CatalogPersist(error.to_string()))?;
        let parent = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| std::path::Path::new("."));
        std::fs::create_dir_all(parent)
            .map_err(|error| PickleError::CatalogPersist(error.to_string()))?;
        crate::sesame::identity::atomic_write_mode(path, &json, Some(0o600))
            .map_err(|error| PickleError::CatalogPersist(error.to_string()))
    }

    /// Load a catalog previously written by [`Self::persist_to`]. A missing
    /// file yields an empty catalog (fresh node); a corrupt file is an
    /// error — silently starting empty would orphan every stored blob.
    pub fn load_from(path: &std::path::Path) -> Result<Self, PickleError> {
        match std::fs::read(path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map_err(|e| PickleError::CatalogPersist(format!("corrupt catalog: {e}"))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(PickleError::CatalogPersist(e.to_string())),
        }
    }

    /// Apply an AttachSignature (set the signature on an existing
    /// manifest). Returns `false` when the digest is unknown, so the
    /// state machine can refuse instead of no-opping (JOB7).
    pub fn apply_attach_signature(&mut self, attach: &AttachSignature) -> bool {
        let mut found = false;
        for manifest in self
            .manifests
            .values_mut()
            .filter(|manifest| manifest.digest == attach.manifest_digest)
        {
            manifest.signature = Some(attach.signature.clone());
            found = true;
        }
        found
    }

    /// Apply a DeleteTag: remove the tag and, when the manifest has no real
    /// tag left, start its expiry clock. The manifest itself stays, still
    /// pullable by digest, until [`Self::apply_expire_manifest`] removes it.
    ///
    /// Returns whether the tag existed.
    pub fn apply_delete_tag(&mut self, delete: &DeleteTag) -> bool {
        let Some(record) = self.tags.remove(&tag_key(&delete.repository, &delete.tag)) else {
            return false;
        };
        let key = manifest_key(&delete.repository, &record.digest);
        if let Some(manifest) = self.manifests.get_mut(&key)
            && manifest.tags.remove(&delete.tag)
            && !has_real_tag(manifest)
        {
            self.untagged_at
                .entry(key)
                .or_insert(delete.deleted_at_unix_ms);
        }
        true
    }

    /// Every real tag, grouped by repository: `(tagged_at, tag)` pairs in
    /// ascending order, so the oldest comes first. Digest pushes aren't
    /// tags and are left out.
    fn real_tags_by_repository(&self) -> BTreeMap<&str, Vec<(u64, &str)>> {
        let mut repositories: BTreeMap<&str, Vec<(u64, &str)>> = BTreeMap::new();
        for (key, record) in &self.tags {
            // A tag can't contain `:`, so the last one splits the key. A
            // push by digest records `repository:sha256:<hex>`: that splits
            // into a "repository" ending `:sha256`, and isn't a tag.
            let Some((repository, tag)) = key.rsplit_once(':') else {
                continue;
            };
            if repository.ends_with(":sha256") || !valid_tag(tag) {
                continue;
            }
            repositories
                .entry(repository)
                .or_default()
                .push((record.tagged_at_unix_ms, tag));
        }
        for tags in repositories.values_mut() {
            tags.sort_unstable();
        }
        repositories
    }

    /// The tags retention should untag at `now_unix_ms`: in each
    /// repository, every real tag older than its newest `keep`, oldest
    /// first, except the ones `pins` protects. A pinned tag stays on top of
    /// the newest `keep`; it doesn't take one of their places.
    pub fn tags_beyond_keep(
        &self,
        keep: std::num::NonZeroU32,
        now_unix_ms: u64,
        pins: &TagPins,
    ) -> Vec<PruneTag> {
        let keep_count = usize::try_from(keep.get()).unwrap_or(usize::MAX);
        let mut plan = Vec::new();
        for (repository, tags) in self.real_tags_by_repository() {
            let beyond = tags.len().saturating_sub(keep_count);
            for &(tagged_at, tag) in &tags[..beyond] {
                let prune = PruneTag {
                    repository: repository.to_string(),
                    tag: tag.to_string(),
                    tagged_at_unix_ms: tagged_at,
                    keep,
                    pruned_at_unix_ms: now_unix_ms,
                };
                if self.prune_refusal(&prune, pins).is_none() {
                    plan.push(prune);
                }
            }
        }
        plan
    }

    /// Why this tag must not be untagged now, or `None` when it may.
    fn prune_refusal(&self, prune: &PruneTag, pins: &TagPins) -> Option<&'static str> {
        let key = tag_key(&prune.repository, &prune.tag);
        let Some(record) = self.tags.get(&key) else {
            return Some("tag no longer exists");
        };
        if record.tagged_at_unix_ms != prune.tagged_at_unix_ms {
            return Some("tag was pushed again since retention was planned");
        }
        let image = self.get_repository_manifest(&prune.repository, &record.digest);
        if pins.pins(&prune.repository, &prune.tag, image) {
            return Some("an app, job or upgrade pins this tag");
        }
        // Count the repository's tags newer than this one, ties broken by
        // name the way planning sorts them.
        let this = (record.tagged_at_unix_ms, prune.tag.as_str());
        let prefix = tag_key(&prune.repository, "");
        let newer = with_prefix(&self.tags, &prefix)
            .filter(|(key, other)| {
                let tag = &key[prefix.len()..];
                valid_tag(tag) && (other.tagged_at_unix_ms, tag) > this
            })
            .count();
        if newer < usize::try_from(prune.keep.get()).unwrap_or(usize::MAX) {
            return Some("tag is among its repository's newest");
        }
        None
    }

    /// Apply a PruneTag: recheck the plan against `pins` (what desired state
    /// pins now), then untag the way [`Self::apply_delete_tag`] does.
    pub fn apply_prune_tag(&mut self, prune: &PruneTag, pins: &TagPins) -> Result<(), String> {
        if let Some(reason) = self.prune_refusal(prune, pins) {
            return Err(reason.to_string());
        }
        self.apply_delete_tag(&DeleteTag {
            repository: prune.repository.clone(),
            tag: prune.tag.clone(),
            deleted_at_unix_ms: prune.pruned_at_unix_ms,
        });
        Ok(())
    }

    /// When a manifest lost its last real tag, if it has none now.
    pub fn untagged_since(&self, repository: &str, digest: &Digest) -> Option<u64> {
        self.untagged_at
            .get(&manifest_key(repository, digest.as_str()))
            .copied()
    }

    /// The manifests the leader should propose to expire at `now_unix_ms`:
    /// untagged for at least `retain`, and not refused by any of the checks
    /// [`Self::apply_expire_manifest`] makes. `pinned` holds every digest an
    /// app or job in desired state pins.
    pub fn expirable_manifests(
        &self,
        now_unix_ms: u64,
        retain: std::time::Duration,
        pinned: &std::collections::HashSet<String>,
    ) -> Vec<ExpireManifest> {
        let retain_ms = u64::try_from(retain.as_millis()).unwrap_or(u64::MAX);
        // Every untagged manifest has an `untagged_at` entry, under the same
        // key as its row: walk the (usually short) clock table, not the
        // catalogue.
        self.untagged_at
            .iter()
            .filter_map(|(key, &untagged_at)| {
                let manifest = self.manifests.get(key)?;
                (now_unix_ms.saturating_sub(untagged_at) >= retain_ms).then(|| ExpireManifest {
                    repository: manifest.repository.clone(),
                    digest: manifest.digest.clone(),
                    untagged_at_unix_ms: untagged_at,
                })
            })
            .filter(|expire| self.expiry_refusal(expire, pinned).is_none())
            .collect()
    }

    /// Why this manifest must not expire now, or `None` when it may.
    fn expiry_refusal(
        &self,
        expire: &ExpireManifest,
        pinned: &std::collections::HashSet<String>,
    ) -> Option<&'static str> {
        let digest = expire.digest.as_str();
        let Some(manifest) = self.get_repository_manifest(&expire.repository, digest) else {
            return Some("manifest no longer exists");
        };
        if has_real_tag(manifest) {
            return Some("manifest is tagged");
        }
        if self.untagged_since(&expire.repository, &expire.digest)
            != Some(expire.untagged_at_unix_ms)
        {
            return Some("manifest was tagged or untagged again since expiry was planned");
        }
        if pinned.contains(digest) {
            return Some("an app or job pins this image");
        }
        // A platform manifest stays while its multi-platform index is
        // catalogued: the index names it, and a pull resolves through it.
        let in_index = self.repository_manifests(&expire.repository).any(|index| {
            index.is_index()
                && index.digest != expire.digest
                && index
                    .layers
                    .iter()
                    .any(|entry| entry.digest.as_str() == digest)
        });
        if in_index {
            return Some("manifest is a platform of a catalogued image index");
        }
        None
    }

    /// Apply an ExpireManifest: recheck that the manifest is still untagged
    /// since the same moment, not pinned (`pinned` holds every digest an
    /// app or job in desired state pins) and not a platform of a catalogued
    /// index, then remove it.
    ///
    /// Blobs no other manifest references lose their holder records too, the
    /// way repository retirement drops them: otherwise the last-copy guard in
    /// [`Self::apply_gc_report`] would keep one copy of each forever. The
    /// two-phase GC then reclaims them as orphans.
    pub fn apply_expire_manifest(
        &mut self,
        expire: &ExpireManifest,
        pinned: &std::collections::HashSet<String>,
    ) -> Result<(), String> {
        if let Some(reason) = self.expiry_refusal(expire, pinned) {
            return Err(reason.to_string());
        }
        let digest = expire.digest.as_str();
        let candidates: std::collections::HashSet<String> = self
            .get_repository_manifest(&expire.repository, digest)
            .map(|manifest| {
                manifest
                    .referenced_digests()
                    .into_iter()
                    .map(|digest| digest.0.clone())
                    .collect()
            })
            .unwrap_or_default();
        let key = manifest_key(&expire.repository, digest);
        self.manifests.remove(&key);
        self.untagged_at.remove(&key);
        let referenced = self.referenced_digest_set();
        self.layer_locations
            .retain(|digest, _| !candidates.contains(digest) || referenced.contains(digest));
        Ok(())
    }

    /// Forget a node in every holder set: it was decommissioned, and its
    /// copies will never serve again.
    pub fn remove_node_holdings(&mut self, node_id: u64) {
        for holders in self.layer_locations.values_mut() {
            holders.remove(&node_id);
        }
    }

    /// The recorded holders of a blob that are live right now. `live` is the
    /// set of nodes gossip reports Alive or Suspect (plus the caller itself).
    pub fn effective_holders(&self, digest: &str, live: &BTreeSet<u64>) -> BTreeSet<u64> {
        self.holders(digest)
            .map(|holders| holders.intersection(live).copied().collect())
            .unwrap_or_default()
    }

    /// Whether some blob this manifest pins has no live holder.
    fn blob_lost(&self, manifest: &ImageManifest, live: &BTreeSet<u64>) -> bool {
        manifest
            .referenced_digests()
            .into_iter()
            .any(|digest| self.effective_holders(digest.as_str(), live).is_empty())
    }

    /// Every catalogued image that can no longer be pulled because some
    /// blob it needs has no live holder (design §7.3, "Lost"). A
    /// multi-platform image is lost when its index or any of its platforms
    /// is. Names are `repository:tag` for each real tag, or
    /// `repository@digest` for an untagged manifest; sorted, no duplicates.
    pub fn lost_images(&self, live: &BTreeSet<u64>) -> Vec<String> {
        let mut lost = BTreeSet::new();
        for manifest in self.manifests.values() {
            let digest = manifest.digest.as_str();
            let platform_lost = manifest.is_index()
                && manifest.layers.iter().any(|entry| {
                    entry.digest != manifest.digest
                        && self
                            .get_repository_manifest(&manifest.repository, entry.digest.as_str())
                            .is_some_and(|platform| self.blob_lost(platform, live))
                });
            if !platform_lost && !self.blob_lost(manifest, live) {
                continue;
            }
            let tags: Vec<&String> = manifest
                .tags
                .iter()
                .filter(|tag| !is_digest_tag(tag))
                .collect();
            if tags.is_empty() {
                lost.insert(format!("{}@{digest}", manifest.repository));
            }
            for tag in tags {
                lost.insert(format!("{}:{tag}", manifest.repository));
            }
        }
        lost.into_iter().collect()
    }
}

// ---------------------------------------------------------------------------
// Image signing
// ---------------------------------------------------------------------------

/// A cryptographic signature over an image manifest digest.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ImageSignature {
    /// How the image was signed.
    pub method: SigningMethod,
    /// Base64-encoded ECDSA P-256 signature over the manifest digest string.
    pub signature: String,
    /// Material needed to verify the signature.
    pub verification_material: VerificationMaterial,
    /// When the signature was created.
    pub signed_at: SystemTime,
}

/// How an image was signed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum SigningMethod {
    /// Keyless signing via workload identity OIDC token.
    /// The build job's SPIFFE identity serves as the signing credential.
    Keyless {
        /// OIDC issuer URL (e.g. "<https://prod.reliaburger.dev>").
        issuer: String,
        /// SPIFFE URI of the signing workload.
        identity: String,
    },
    /// External key-based signing (cosign-compatible).
    ExternalKey {
        /// Identifier for the signing key (matches trust policy).
        key_id: String,
    },
}

/// Material needed to verify an image signature.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum VerificationMaterial {
    /// DER-encoded X.509 certificate chain (leaf, intermediate, root).
    CertificateChain(Vec<Vec<u8>>),
    /// DER-encoded ECDSA P-256 public key.
    PublicKey(Vec<u8>),
}

/// Attach a signature to an existing manifest in Raft.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AttachSignature {
    /// Digest of the manifest to sign.
    pub manifest_digest: Digest,
    /// The signature to attach.
    pub signature: ImageSignature,
}

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// Errors from Pickle operations.
#[derive(Debug, thiserror::Error)]
pub enum PickleError {
    #[error("physical image storage quota exceeded")]
    StorageQuotaExceeded,
    /// The store holds as many payload files as `[images] max_files` allows
    /// (#2431). Each uploaded blob is two files: the blob and its receipt.
    #[error(
        "image store holds {limit} files, the limit set by [images] max_files; \
         raise it, or let GC reclaim unused images"
    )]
    StorageFileLimitExceeded { limit: usize },
    /// Lease authority or exact repository ownership could not be established.
    #[error("repository lease denied: {0}")]
    LeaseDenied(String),
    #[error("invalid digest: {0}")]
    InvalidDigest(String),
    #[error("blob not found: {0}")]
    BlobNotFound(Digest),
    #[error("manifest not found: {repository}:{tag}")]
    ManifestNotFound { repository: String, tag: String },
    #[error("missing layer: {0}")]
    MissingLayer(Digest),
    /// A multi-platform image offers nothing this node can run.
    #[error("image index has no manifest for linux/{architecture}")]
    NoPlatformManifest {
        /// The OCI name of the architecture asked for.
        architecture: String,
        /// The platforms the index does name.
        offered: Vec<String>,
    },
    #[error("upload session not found: {0}")]
    UploadNotFound(String),
    #[error("invalid upload id: {0}")]
    InvalidUploadId(String),
    #[error("digest mismatch: expected {expected}, got {actual}")]
    DigestMismatch { expected: Digest, actual: Digest },
    #[error("replication failed: {0}")]
    ReplicationFailed(String),
    /// The upstream registry answered that it has no such image, or won't
    /// show it to this node (401, 403 or 404): asking again won't help.
    #[error("{0}")]
    UpstreamImageMissing(String),
    /// The cluster runs plaintext transports, and the registry leader's
    /// propose and query endpoints accept only mTLS node certificates
    /// (#792), so this node can't forward or replicate registry state.
    #[error(
        "the registry needs mTLS: its leader accepts replication and forwarded queries only \
         from nodes with a cluster certificate, and this cluster runs plaintext transports; \
         start the cluster with TLS (`relish init`, then `relish join` on each node)"
    )]
    RegistryNeedsMtls,
    /// No live node holds some blob the image needs (design §7.3): only a
    /// fresh push brings it back.
    #[error(
        "image {repository}@{} is lost: no live node holds {missing} of its blobs; re-push it",
        digest.as_str()
    )]
    ImageLost {
        repository: String,
        digest: Digest,
        missing: usize,
    },
    #[error("catalog persistence failed: {0}")]
    CatalogPersist(String),
    #[error("signature verification failed: {0}")]
    SignatureError(String),
    #[error("io error: {0}")]
    Io(std::io::Error),
}

crate::error_chain::cause_from!(PickleError::Io(std::io::Error),);

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repository_lease_generation_survives_catalogue_reload() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("catalogue.json");
        let catalog: ManifestCatalog = serde_json::from_value(serde_json::json!({
            "manifests": {}, "tags": {}, "layer_locations": {},
            "repository_owners": {"rbtest-run1/web": "run1"}
        }))
        .unwrap();
        catalog.persist_to(&path).unwrap();
        let reloaded = ManifestCatalog::load_from(&path).unwrap();
        assert_eq!(
            serde_json::to_value(reloaded).unwrap()["repository_owners"]["rbtest-run1/web"],
            "run1"
        );
    }

    #[test]
    fn repository_generation_refuses_stale_cleanup_and_unowned_metadata() {
        let mut catalog = ManifestCatalog::default();
        catalog.claim_repository("rbtest-run1/web", "run1").unwrap();
        catalog.claim_repository("rbtest-run1/web", "run1").unwrap();
        assert!(catalog.claim_repository("rbtest-run1/web", "run2").is_err());
        assert!(
            catalog
                .retire_leased_repository("rbtest-run1/web", "run2")
                .is_err()
        );
        assert_eq!(catalog.repository_owners["rbtest-run1/web"], "run1");
        catalog
            .retire_leased_repository("rbtest-run1/web", "run1")
            .unwrap();
        catalog
            .retire_leased_repository("rbtest-run1/web", "run1")
            .unwrap();
        catalog.claim_repository("rbtest-run1/web", "run2").unwrap();
        assert!(
            catalog
                .retire_leased_repository("rbtest-run1/web", "run1")
                .is_err()
        );
        assert_eq!(catalog.repository_owners["rbtest-run1/web"], "run2");
        catalog.apply_manifest_commit(&ManifestCommit {
            observed_gc_generation: 0,
            manifest: test_manifest("rbtest-legacy/web", "a"),
            tag: "latest".into(),
            holder_nodes: BTreeSet::from([1]),
        });
        assert!(
            catalog
                .claim_repository("rbtest-legacy/web", "run1")
                .is_err()
        );
        assert!(
            catalog
                .retire_leased_repository("rbtest-legacy/web", "run1")
                .is_err()
        );
        assert!(
            catalog
                .get_manifest_by_tag("rbtest-legacy/web", "latest")
                .is_some()
        );
        assert!(catalog.claim_repository("ordinary", "run1").is_err());
    }

    /// L10 regression: the catalog used to be `default()` on every
    /// boot, so image metadata evaporated on restart.
    #[test]
    fn catalog_persists_and_reloads_across_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("catalog.json");

        let mut catalog = ManifestCatalog::default();
        catalog.apply_update_locations(&UpdateLayerLocations {
            updates: vec![(
                Digest(format!("sha256:{:0>64}", "cafe")),
                BTreeSet::from([3, 9]),
            )],
        });
        catalog.persist_to(&path).unwrap();

        let reloaded = ManifestCatalog::load_from(&path).unwrap();
        assert_eq!(
            reloaded.layer_holders(&format!("sha256:{:0>64}", "cafe")),
            BTreeSet::from([3, 9])
        );
    }

    /// REG5: a durable catalogue persist leaves no torn file and no
    /// leftover temp — the reload sees exactly what was written, and a
    /// crash between temp-write and rename would have kept the old file.
    #[test]
    fn catalog_persist_leaves_no_temp_and_reloads_exactly() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("catalog.json");

        let mut catalog = ManifestCatalog::default();
        catalog.apply_update_locations(&UpdateLayerLocations {
            updates: vec![(
                Digest(format!("sha256:{:0>64}", "feed")),
                BTreeSet::from([1, 2]),
            )],
        });
        catalog.persist_to(&path).unwrap();

        // No stray temp files alongside the catalogue.
        let temps: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp"))
            .collect();
        assert!(temps.is_empty(), "persist left a temp file: {temps:?}");

        let reloaded = ManifestCatalog::load_from(&path).unwrap();
        assert_eq!(
            reloaded.layer_holders(&format!("sha256:{:0>64}", "feed")),
            BTreeSet::from([1, 2])
        );
    }

    /// REG5: an old catalogue survives a crash during a re-persist. A
    /// leftover temp from an interrupted persist must never be mistaken
    /// for the catalogue — the committed file still loads.
    #[test]
    fn catalog_persist_torn_write_keeps_the_old_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("catalog.json");

        let mut catalog = ManifestCatalog::default();
        catalog.apply_update_locations(&UpdateLayerLocations {
            updates: vec![(Digest(format!("sha256:{:0>64}", "aa")), BTreeSet::from([1]))],
        });
        catalog.persist_to(&path).unwrap();

        // Simulate an interrupted re-persist: a stray temp alongside.
        std::fs::write(
            dir.path().join(format!("catalog.{:032x}.json.tmp", 0u128)),
            b"half-written {{{",
        )
        .unwrap();

        let reloaded = ManifestCatalog::load_from(&path).unwrap();
        assert_eq!(
            reloaded.layer_holders(&format!("sha256:{:0>64}", "aa")),
            BTreeSet::from([1])
        );
    }

    #[test]
    fn catalog_load_missing_file_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        let catalog = ManifestCatalog::load_from(&dir.path().join("nope.json")).unwrap();
        assert!(catalog.manifests.is_empty());
    }

    #[test]
    fn catalog_load_corrupt_file_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("catalog.json");
        std::fs::write(&path, b"not json at all {{{").unwrap();
        // Silently starting empty would orphan every stored blob.
        assert!(ManifestCatalog::load_from(&path).is_err());
    }

    /// REG7/D11: the GC apply rechecks the full catalogue reference set at
    /// approval time. A blob nominated as an orphan, but re-referenced by a
    /// manifest committed between nomination and approval, must NOT be
    /// deleted — even though its holder set would otherwise allow it.
    #[test]
    fn gc_report_apply_refuses_a_still_referenced_blob() {
        let mut catalog = ManifestCatalog::default();
        let manifest = test_manifest("myapp", "mfst1");
        let layer = manifest.layers[0].digest.clone();

        // Two nodes hold the layer, so holder bookkeeping alone would
        // approve a deletion — but the manifest still references it.
        catalog.apply_manifest_commit(&ManifestCommit {
            observed_gc_generation: 0,
            manifest,
            tag: "latest".to_string(),
            holder_nodes: BTreeSet::from([1, 2]),
        });

        let approved = catalog.apply_gc_report(&GcReport {
            node_id: 1,
            deleted_layers: vec![layer.clone()],
        });

        assert!(
            approved.is_empty(),
            "a catalogued manifest's layer must never be approved for deletion"
        );
        // And the holder set is untouched — the layer stays put.
        assert_eq!(
            catalog.layer_holders(layer.as_str()),
            BTreeSet::from([1, 2])
        );
    }

    #[test]
    fn gc_reapproval_preserves_the_last_holder_and_rechecks_new_references() {
        let mut catalog = ManifestCatalog::default();
        let manifest = test_manifest("ordinary", "mfst1");
        let layer = manifest.layers[0].digest.clone();
        catalog.apply_update_locations(&UpdateLayerLocations {
            updates: vec![(layer.clone(), BTreeSet::from([1, 2]))],
        });
        let report = GcReport {
            node_id: 1,
            deleted_layers: vec![layer.clone()],
        };
        assert_eq!(catalog.apply_gc_report(&report), vec![layer.clone()]);
        // Simulate restart after approval but before physical deletion.
        let mut catalog: ManifestCatalog =
            serde_json::from_slice(&serde_json::to_vec(&catalog).unwrap()).unwrap();
        assert_eq!(catalog.apply_gc_report(&report), vec![layer.clone()]);
        assert!(
            catalog
                .apply_gc_report(&GcReport {
                    node_id: 2,
                    deleted_layers: vec![layer.clone()]
                })
                .is_empty()
        );
        catalog.apply_manifest_commit(&ManifestCommit {
            observed_gc_generation: 0,
            manifest,
            tag: "latest".into(),
            holder_nodes: BTreeSet::from([2]),
        });
        assert!(catalog.apply_gc_report(&report).is_empty());
        assert_eq!(catalog.layer_holders(layer.as_str()), BTreeSet::from([2]));
    }

    #[test]
    fn gc_report_apply_rejects_last_copy_and_approves_orphans() {
        let mut catalog = ManifestCatalog::default();
        let tracked = Digest(format!("sha256:{:0>64}", "aa"));
        let orphan = Digest(format!("sha256:{:0>64}", "bb"));
        catalog.apply_update_locations(&UpdateLayerLocations {
            updates: vec![(tracked.clone(), BTreeSet::from([1]))],
        });

        let approved = catalog.apply_gc_report(&GcReport {
            node_id: 1,
            deleted_layers: vec![tracked.clone(), orphan.clone()],
        });

        // The sole tracked copy is refused; the untracked orphan passes.
        assert_eq!(approved, vec![orphan]);
        assert_eq!(
            catalog.layer_holders(tracked.as_str()),
            BTreeSet::from([1]),
            "sole holder must be preserved"
        );
    }

    #[test]
    fn digest_new_valid() {
        let d =
            Digest::new("sha256:abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789")
                .unwrap();
        assert_eq!(
            d.hex(),
            "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789"
        );
    }

    #[test]
    fn digest_new_missing_prefix() {
        assert!(Digest::new("abcdef01234567890123456789012345").is_err());
    }

    #[test]
    fn digest_new_wrong_algorithm() {
        assert!(
            Digest::new("md5:abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789")
                .is_err()
        );
    }

    #[test]
    fn digest_new_wrong_length() {
        assert!(Digest::new("sha256:abcdef").is_err());
    }

    #[test]
    fn digest_new_invalid_hex() {
        assert!(
            Digest::new("sha256:gggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggg")
                .is_err()
        );
    }

    #[test]
    fn digest_new_empty() {
        assert!(Digest::new("").is_err());
    }

    #[test]
    fn digest_display_abbreviated() {
        let d = Digest::from_sha256_hex(
            "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789",
        );
        let display = format!("{d}");
        assert_eq!(display, "sha256:abcdef012345...");
    }

    #[test]
    fn digest_from_sha256_hex() {
        let d = Digest::from_sha256_hex(
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        );
        assert_eq!(
            d.as_str(),
            "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
        );
    }

    #[test]
    fn digest_serde_round_trip() {
        let d = Digest::from_sha256_hex(
            "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789",
        );
        let json = serde_json::to_string(&d).unwrap();
        let decoded: Digest = serde_json::from_str(&json).unwrap();
        assert_eq!(d, decoded);
    }

    fn test_digest(suffix: &str) -> Digest {
        Digest(format!("sha256:{suffix:0>64}"))
    }

    fn test_layer(suffix: &str, size: u64) -> LayerDescriptor {
        LayerDescriptor {
            digest: test_digest(suffix),
            size,
            media_type: "application/vnd.oci.image.layer.v1.tar+gzip".to_string(),
            platform: None,
        }
    }

    #[test]
    fn repository_retirement_preserves_shared_references_and_unpins_exclusive_orphans() {
        let mut catalog = ManifestCatalog::default();
        let mut ordinary = test_manifest("ordinary", "a");
        let mut owned = ordinary.clone();
        owned.repository = "rbtest-run1/web".into();
        let unique = test_manifest("rbtest-run1/web", "b");
        ordinary.signature = Some(ImageSignature {
            method: SigningMethod::ExternalKey {
                key_id: "test".into(),
            },
            signature: "signature".into(),
            verification_material: VerificationMaterial::PublicKey(vec![1]),
            signed_at: std::time::SystemTime::UNIX_EPOCH,
        });
        for (manifest, tag) in [
            (ordinary.clone(), "latest"),
            (owned, "shared"),
            (unique.clone(), "unique"),
        ] {
            catalog.apply_manifest_commit(&ManifestCommit {
                observed_gc_generation: 0,
                manifest,
                tag: tag.into(),
                holder_nodes: BTreeSet::from([1]),
            });
        }
        // Digest-addressed publication uses a reference containing a colon.
        catalog.apply_manifest_commit(&ManifestCommit {
            observed_gc_generation: 0,
            manifest: unique.clone(),
            tag: unique.digest.as_str().into(),
            holder_nodes: BTreeSet::from([1]),
        });
        catalog.retire_repository("rbtest-run1/web");
        assert!(catalog.tags_for_repository("rbtest-run1/web").is_empty());
        assert!(
            catalog
                .get_repository_manifest("rbtest-run1/web", unique.digest.as_str())
                .is_none()
        );
        assert!(
            catalog
                .get_manifest_by_tag("ordinary", "latest")
                .unwrap()
                .signature
                .is_some()
        );
        let all = catalog.referenced_digest_set();
        let unique_digest = unique.digest.clone();
        assert!(!all.contains(unique_digest.as_str()));
        let shared_digest = ordinary.digest.clone();
        let approved = catalog.apply_gc_report(&GcReport {
            node_id: 1,
            deleted_layers: vec![unique_digest.clone(), shared_digest],
        });
        assert_eq!(approved, vec![unique_digest]);
        let saved = catalog.clone();
        catalog.retire_repository("rbtest-run1/web");
        assert_eq!(
            serde_json::to_value(&catalog).unwrap(),
            serde_json::to_value(saved).unwrap()
        );
    }

    /// #2413: tags are keyed `repository:tag`, so a repository with a `:`
    /// or a tag with one could share a key with another pair. The catalogue
    /// takes only names and tags from the OCI grammar, whatever path a
    /// commit arrived by, so no two pairs can collide.
    #[test]
    fn tags_of_two_repositories_never_share_a_key() {
        let mut catalog = ManifestCatalog::default();
        let commit = |repository: &str, suffix: &str, tag: &str| ManifestCommit {
            observed_gc_generation: 0,
            manifest: test_manifest(repository, suffix),
            tag: tag.into(),
            holder_nodes: BTreeSet::from([1]),
        };
        catalog.apply_manifest_commit(&commit("a", "a", "x"));
        catalog.apply_manifest_commit(&commit("a:x", "b", "y"));
        catalog.apply_manifest_commit(&commit("a", "c", "x:y"));
        assert_eq!(
            catalog
                .get_manifest_by_tag("a", "x")
                .map(|m| m.digest.clone()),
            Some(test_digest("a"))
        );
        assert!(catalog.get_manifest_by_tag("a:x", "y").is_none());
        assert!(catalog.get_manifest_by_tag("a", "x:y").is_none());
        assert_eq!(catalog.tags_for_repository("a"), vec!["x".to_string()]);
        assert_eq!(catalog.manifests.len(), 1);
    }

    /// #2539: the catalogue is part of every Raft snapshot and of
    /// `catalog.json`, so the same images serialise to the same bytes
    /// whatever order their pushes arrived in.
    #[test]
    fn a_catalogue_serialises_the_same_whatever_the_push_order() {
        let pushes = [
            ("web", "one", "v1"),
            ("api", "two", "v1"),
            ("web", "three", "v2"),
        ];
        let catalogue = |order: &[usize]| {
            let mut catalog = ManifestCatalog::default();
            for &index in order {
                let (repository, digest, tag) = pushes[index];
                catalog.apply_manifest_commit(&ManifestCommit {
                    observed_gc_generation: 0,
                    manifest: test_manifest(repository, digest),
                    tag: tag.into(),
                    holder_nodes: BTreeSet::from([1]),
                });
            }
            serde_json::to_string(&catalog).unwrap()
        };
        assert_eq!(catalogue(&[0, 1, 2]), catalogue(&[2, 1, 0]));
        assert_eq!(catalogue(&[0, 1, 2]), catalogue(&[1, 0, 2]));
    }

    /// #2427: GC asks for the holders of every local blob, so the lookup is
    /// a map lookup, not a scan of `layer_locations` per blob.
    #[test]
    fn layer_holders_is_answered_from_an_index() {
        let catalog = ManifestCatalog {
            layer_locations: (0..10_000u64)
                .map(|index| {
                    (
                        test_digest(&format!("{index:x}")).0,
                        BTreeSet::from([index]),
                    )
                })
                .collect(),
            ..Default::default()
        };
        assert_eq!(catalog.layer_locations.len(), 10_000);
        let last = test_digest(&format!("{:x}", 9_999));
        assert_eq!(
            catalog.holders(last.as_str()),
            Some(&BTreeSet::from([9_999]))
        );
        assert_eq!(catalog.holders(test_digest("absent").as_str()), None);
    }

    /// #2427: every push rewrites the catalogue file, so it's compact JSON,
    /// not pretty-printed.
    #[test]
    fn the_persisted_catalogue_is_compact_json() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("catalog.json");
        let mut catalog = ManifestCatalog::default();
        catalog.apply_manifest_commit(&ManifestCommit {
            observed_gc_generation: 0,
            manifest: test_manifest("web", "a"),
            tag: "v1".into(),
            holder_nodes: BTreeSet::from([1]),
        });
        catalog.persist_to(&path).unwrap();
        let written = std::fs::read(&path).unwrap();
        assert!(!written.contains(&b'\n'), "pretty-printed catalogue");
        let reloaded = ManifestCatalog::load_from(&path).unwrap();
        assert!(reloaded.get_manifest_by_tag("web", "v1").is_some());
    }

    #[test]
    fn repository_names_follow_the_oci_grammar() {
        for name in [
            "web",
            "team-a/web",
            "a/b/c",
            "web.api",
            "web_api",
            "web__api",
            "web---api",
            "0web",
            "reliaburger-bun",
            "rbtest-1234/web",
            // Names the cluster makes itself.
            "_buildcontext",
            "cache/docker.io/library/redis",
            "cache/localhost:5000/team/app",
        ] {
            assert!(valid_repository_name(name), "{name:?}");
        }
        let too_long = format!("{}/web", "a".repeat(252));
        for name in [
            "",
            "Web",
            "web/",
            "/web",
            "team//web",
            "-web",
            "web-",
            "web..api",
            "web___api",
            "web._api",
            "web:x",
            "Web%20App",
            "_other",
            "cache/",
            "cache/../web",
            too_long.as_str(),
        ] {
            assert!(!valid_repository_name(name), "{name:?}");
        }
    }

    #[test]
    fn tags_follow_the_oci_grammar() {
        let longest = "t".repeat(128);
        for tag in [
            "v1",
            "latest",
            "_x",
            "1.2.3-rc.1",
            "A_b-C.d",
            longest.as_str(),
        ] {
            assert!(valid_tag(tag), "{tag:?}");
        }
        let too_long = "t".repeat(129);
        for tag in ["", ".x", "-x", "x:y", "x/y", "x y", too_long.as_str()] {
            assert!(!valid_tag(tag), "{tag:?}");
        }
    }

    fn test_manifest(repo: &str, digest_suffix: &str) -> ImageManifest {
        ImageManifest {
            digest: test_digest(digest_suffix),
            config: test_layer("cfg1", 1024),
            layers: vec![test_layer("layer1", 10240), test_layer("layer2", 20480)],
            repository: repo.to_string(),
            tags: BTreeSet::new(),
            total_size: 31744,
            pushed_at: SystemTime::UNIX_EPOCH,
            pushed_by: 1,
            signature: None,
        }
    }

    /// Commit a two-platform image the way a multi-arch push does: each
    /// platform manifest by digest, then the index under `tag`.
    fn commit_multi_platform(catalog: &mut ManifestCatalog, repository: &str, tag: &str) {
        let mut entries = Vec::new();
        for (suffix, platform, size) in [("a1", "linux/amd64", 100), ("a2", "linux/arm64/v8", 200)]
        {
            let mut image = test_manifest(repository, suffix);
            image.layers.truncate(1);
            image.total_size = size;
            entries.push(LayerDescriptor {
                digest: image.digest.clone(),
                size: 10,
                media_type: "application/vnd.oci.image.manifest.v1+json".to_string(),
                platform: Some(platform.to_string()),
            });
            catalog.apply_manifest_commit(&ManifestCommit {
                observed_gc_generation: 0,
                tag: image.digest.as_str().to_string(),
                manifest: image,
                holder_nodes: BTreeSet::from([1]),
            });
        }
        let digest = test_digest("1d");
        catalog.apply_manifest_commit(&ManifestCommit {
            observed_gc_generation: 0,
            manifest: ImageManifest {
                config: LayerDescriptor {
                    digest: digest.clone(),
                    size: 300,
                    media_type: "application/vnd.oci.image.index.v1+json".to_string(),
                    platform: None,
                },
                digest,
                layers: entries,
                repository: repository.to_string(),
                tags: BTreeSet::new(),
                total_size: 320,
                pushed_at: SystemTime::UNIX_EPOCH,
                pushed_by: 1,
                signature: None,
            },
            tag: tag.to_string(),
            holder_nodes: BTreeSet::from([1]),
        });
    }

    #[test]
    fn a_multi_platform_image_is_one_listing_row_with_its_platforms() {
        let mut catalog = ManifestCatalog::default();
        commit_multi_platform(&mut catalog, "burger", "v1");
        catalog.apply_manifest_commit(&ManifestCommit {
            observed_gc_generation: 0,
            manifest: test_manifest("podinfo", "b1"),
            tag: "6.5".into(),
            holder_nodes: BTreeSet::from([1]),
        });

        let mut images = catalog.images();
        images.sort_by(|a, b| a.repository.cmp(&b.repository));
        assert_eq!(
            images.len(),
            2,
            "platform manifests get no rows: {images:?}"
        );

        let burger = &images[0];
        assert_eq!(burger.digest, test_digest("1d").as_str());
        assert_eq!(burger.tags, BTreeSet::from(["v1".to_string()]));
        let platforms: Vec<(&str, &str, usize, u64)> = burger
            .platforms
            .iter()
            .map(|p| {
                (
                    p.platform.as_str(),
                    p.digest.as_str(),
                    p.layers,
                    p.total_size,
                )
            })
            .collect();
        assert_eq!(
            platforms,
            vec![
                ("linux/amd64", test_digest("a1").as_str(), 1, 100),
                ("linux/arm64/v8", test_digest("a2").as_str(), 1, 200),
            ]
        );
        assert_eq!(burger.total_size, 300, "the platforms' sizes, summed");

        let podinfo = &images[1];
        assert!(podinfo.platforms.is_empty());
        assert_eq!(podinfo.layers, 2);
    }

    #[test]
    fn a_platform_manifest_with_a_real_tag_keeps_its_own_row() {
        let mut catalog = ManifestCatalog::default();
        commit_multi_platform(&mut catalog, "burger", "v1");
        catalog.apply_manifest_commit(&ManifestCommit {
            observed_gc_generation: 0,
            manifest: catalog
                .get_repository_manifest("burger", test_digest("a2").as_str())
                .cloned()
                .unwrap(),
            tag: "v1-arm64".into(),
            holder_nodes: BTreeSet::from([1]),
        });
        let images = catalog.images();
        let tagged = images
            .iter()
            .find(|image| image.digest == test_digest("a2").as_str())
            .expect("a tagged platform manifest is listed");
        assert_eq!(tagged.tags, BTreeSet::from(["v1-arm64".to_string()]));
    }

    /// Remove every `key` from a JSON tree, producing what a binary from
    /// before the field existed would have written.
    fn strip_key(value: &mut serde_json::Value, key: &str) {
        match value {
            serde_json::Value::Object(map) => {
                map.remove(key);
                map.values_mut().for_each(|v| strip_key(v, key));
            }
            serde_json::Value::Array(items) => items.iter_mut().for_each(|v| strip_key(v, key)),
            _ => {}
        }
    }

    /// An index whose entries name no platform (OCI makes `platform`
    /// optional) is still one image, with its platforms listed as `unknown`.
    #[test]
    fn an_index_without_entry_platforms_lists_them_as_unknown() {
        let mut catalog = ManifestCatalog::default();
        commit_multi_platform(&mut catalog, "burger", "v1");
        catalog.apply_manifest_commit(&ManifestCommit {
            observed_gc_generation: 0,
            manifest: test_manifest("podinfo", "b1"),
            tag: "6.5".into(),
            holder_nodes: BTreeSet::from([1]),
        });
        let mut old = serde_json::to_value(&catalog).unwrap();
        strip_key(&mut old, "platform");
        assert!(!old.to_string().contains("\"platform\""));

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("catalog.json");
        std::fs::write(&path, old.to_string()).unwrap();
        let loaded = ManifestCatalog::load_from(&path).unwrap();

        let mut images = loaded.images();
        images.sort_by(|a, b| a.repository.cmp(&b.repository));
        assert_eq!(images.len(), 2);
        let names: Vec<&str> = images[0]
            .platforms
            .iter()
            .map(|p| p.platform.as_str())
            .collect();
        assert_eq!(names, vec!["unknown", "unknown"]);
        assert!(images[1].platforms.is_empty());
        assert_eq!(images[1].layers, 2);
    }

    #[test]
    fn an_image_summary_without_platforms_omits_the_field() {
        let mut catalog = ManifestCatalog::default();
        catalog.apply_manifest_commit(&ManifestCommit {
            observed_gc_generation: 0,
            manifest: test_manifest("podinfo", "b1"),
            tag: "6.5".into(),
            holder_nodes: BTreeSet::from([1]),
        });
        let json = serde_json::to_value(&catalog.images()[0]).unwrap();
        assert!(json.get("platforms").is_none(), "{json}");
    }

    #[test]
    fn repository_views_preserve_shared_holders_without_other_repository_metadata() {
        let mut catalog = ManifestCatalog::default();
        for (repository, digest, holder) in [
            ("rbtest-a/web", "shared", 1),
            ("ordinary", "shared", 2),
            ("rbtest-b/web", "other", 3),
        ] {
            catalog.apply_manifest_commit(&ManifestCommit {
                observed_gc_generation: 0,
                manifest: test_manifest(repository, digest),
                tag: "latest".into(),
                holder_nodes: BTreeSet::from([holder]),
            });
        }
        catalog
            .repository_owners
            .insert("rbtest-a/web".into(), "a".into());
        catalog
            .repository_owners
            .insert("rbtest-b/web".into(), "b".into());
        let view = catalog.repository_view("rbtest-a/web");
        assert_eq!(view.manifests.len(), 1);
        assert_eq!(view.tags.len(), 1);
        assert_eq!(
            view.repository_owners,
            BTreeMap::from([("rbtest-a/web".into(), "a".into())])
        );
        assert!(view.get_manifest_by_tag("ordinary", "latest").is_none());
        assert!(view.get_manifest_by_tag("rbtest-b/web", "latest").is_none());
        assert!(
            !view
                .layer_locations
                .iter()
                .any(|(digest, _)| digest == test_digest("other").as_str())
        );
        assert_eq!(
            view.layer_holders(test_digest("shared").as_str()),
            BTreeSet::from([1, 2])
        );
        let empty = catalog.repository_view("absent");
        assert!(
            empty.manifests.is_empty()
                && empty.tags.is_empty()
                && empty.layer_locations.is_empty()
                && empty.repository_owners.is_empty()
        );
    }

    #[test]
    fn image_manifest_all_digests() {
        let m = test_manifest("myapp", "mfst1");
        let digests = m.all_digests();
        assert_eq!(digests.len(), 3); // config + 2 layers
    }

    #[test]
    fn referenced_digests_include_the_manifest_blob() {
        let m = test_manifest("myapp", "mfst1");
        let digests = m.referenced_digests();
        assert_eq!(digests.len(), 4); // manifest + config + 2 layers
        assert!(digests.contains(&&m.digest));
    }

    /// REG1: an index pseudo-manifest uses its own blob as the config
    /// descriptor — the digest must not be pinned twice.
    #[test]
    fn referenced_digests_deduplicate_self_referencing_config() {
        let mut m = test_manifest("myapp", "mfst1");
        m.config = LayerDescriptor {
            digest: m.digest.clone(),
            size: 100,
            media_type: "application/vnd.oci.image.index.v1+json".to_string(),
            platform: None,
        };
        m.layers.clear();
        assert_eq!(m.referenced_digests(), vec![&m.digest]);
    }

    /// REG1: committing a manifest must record the pusher as a holder
    /// of the manifest's own blob, not just its config and layers —
    /// otherwise GC sees it as an orphan and the heal loop never
    /// replicates it.
    #[test]
    fn manifest_commit_records_holders_for_the_manifest_blob() {
        let mut catalog = ManifestCatalog::default();
        let m = test_manifest("myapp", "mfst1");

        catalog.apply_manifest_commit(&ManifestCommit {
            observed_gc_generation: 0,
            manifest: m.clone(),
            tag: "latest".to_string(),
            holder_nodes: BTreeSet::from([1, 2]),
        });

        assert_eq!(
            catalog.layer_holders(m.digest.as_str()),
            BTreeSet::from([1, 2]),
            "the manifest's own blob must have holders"
        );
    }

    #[test]
    fn image_manifest_serde_round_trip() {
        let m = test_manifest("myapp", "mfst1");
        let json = serde_json::to_string(&m).unwrap();
        let decoded: ImageManifest = serde_json::from_str(&json).unwrap();
        assert_eq!(m, decoded);
    }

    #[test]
    fn manifest_catalog_commit_and_lookup() {
        let mut catalog = ManifestCatalog::default();
        let manifest = test_manifest("myapp", "mfst1");

        let commit = ManifestCommit {
            observed_gc_generation: 0,
            manifest: manifest.clone(),
            tag: "latest".to_string(),
            holder_nodes: BTreeSet::from([1, 2]),
        };
        catalog.apply_manifest_commit(&commit);

        let found = catalog.get_manifest_by_tag("myapp", "latest").unwrap();
        assert_eq!(found.digest, manifest.digest);
        assert!(found.tags.contains("latest"));
    }

    #[test]
    fn manifest_catalog_tag_update_changes_digest() {
        let mut catalog = ManifestCatalog::default();

        let m1 = test_manifest("myapp", "mfst1");
        catalog.apply_manifest_commit(&ManifestCommit {
            observed_gc_generation: 0,
            manifest: m1.clone(),
            tag: "latest".to_string(),
            holder_nodes: BTreeSet::from([1]),
        });

        let m2 = test_manifest("myapp", "mfst2");
        catalog.apply_manifest_commit(&ManifestCommit {
            observed_gc_generation: 0,
            manifest: m2.clone(),
            tag: "latest".to_string(),
            holder_nodes: BTreeSet::from([1]),
        });

        let found = catalog.get_manifest_by_tag("myapp", "latest").unwrap();
        assert_eq!(found.digest, m2.digest);
    }

    #[test]
    fn manifest_catalog_tags_for_repository() {
        let mut catalog = ManifestCatalog::default();
        let m = test_manifest("myapp", "mfst1");

        catalog.apply_manifest_commit(&ManifestCommit {
            observed_gc_generation: 0,
            manifest: m.clone(),
            tag: "latest".to_string(),
            holder_nodes: BTreeSet::from([1]),
        });
        catalog.apply_manifest_commit(&ManifestCommit {
            observed_gc_generation: 0,
            manifest: m,
            tag: "v1.0".to_string(),
            holder_nodes: BTreeSet::from([1]),
        });

        let tags = catalog.tags_for_repository("myapp");
        assert_eq!(tags.len(), 2);
        assert!(tags.contains(&"latest".to_string()));
        assert!(tags.contains(&"v1.0".to_string()));
    }

    #[test]
    fn identical_manifests_keep_repository_ownership_through_retirement() {
        let mut catalog = ManifestCatalog::default();
        let ordinary = test_manifest("production/app", "shared-manifest");
        let mut leased = ordinary.clone();
        leased.repository = "rbtest-owned/app".into();
        for manifest in [ordinary.clone(), leased] {
            catalog.apply_manifest_commit(&ManifestCommit {
                observed_gc_generation: 0,
                manifest,
                tag: "latest".into(),
                holder_nodes: BTreeSet::from([1]),
            });
        }
        assert_eq!(catalog.manifests.len(), 2);
        for repository in ["production/app", "rbtest-owned/app"] {
            let manifest = catalog.get_manifest_by_tag(repository, "latest").unwrap();
            assert_eq!(manifest.repository, repository);
            assert_eq!(manifest.tags, BTreeSet::from(["latest".into()]));
        }
        // An operator/test tag deletion must untag only its repository's row.
        catalog.apply_delete_tag(&DeleteTag {
            repository: "rbtest-owned/app".into(),
            tag: "latest".into(),
            deleted_at_unix_ms: 1,
        });
        assert_eq!(
            catalog.untagged_since("production/app", &ordinary.digest),
            None
        );
        assert_eq!(
            catalog.untagged_since("rbtest-owned/app", &ordinary.digest),
            Some(1)
        );
        let retained = catalog
            .get_manifest_by_tag("production/app", "latest")
            .unwrap();
        assert_eq!(retained.repository, "production/app");
        assert_eq!(retained.tags, BTreeSet::from(["latest".into()]));
        assert!(
            catalog
                .get_manifest_by_tag("rbtest-owned/app", "latest")
                .is_none()
        );
        assert!(
            catalog
                .apply_gc_report(&GcReport {
                    node_id: 1,
                    deleted_layers: ordinary.referenced_digests().into_iter().cloned().collect(),
                })
                .is_empty()
        );
    }

    #[test]
    fn moving_a_tag_preserves_the_verified_digest_in_its_repository() {
        let mut catalog = ManifestCatalog::default();
        let original = test_manifest("one", "original");
        let mut other = original.clone();
        other.repository = "two".into();
        for manifest in [original.clone(), other, test_manifest("one", "replacement")] {
            catalog.apply_manifest_commit(&ManifestCommit {
                observed_gc_generation: 0,
                manifest,
                tag: "latest".into(),
                holder_nodes: BTreeSet::from([1]),
            });
        }
        assert_eq!(catalog.manifests.len(), 3);
        assert!(
            catalog
                .get_repository_manifest("one", original.digest.as_str())
                .unwrap()
                .tags
                .is_empty()
        );
        assert_eq!(
            catalog.get_manifest_by_tag("two", "latest").unwrap().digest,
            original.digest
        );
        assert_ne!(
            catalog.get_manifest_by_tag("one", "latest").unwrap().digest,
            original.digest
        );
    }

    #[test]
    fn content_signatures_survive_repository_copies_and_tag_refresh() {
        let mut catalog = ManifestCatalog::default();
        let original = test_manifest("one", "signed");
        for repository in ["one", "two", "three", "one"] {
            let mut manifest = original.clone();
            manifest.repository = repository.into();
            catalog.apply_manifest_commit(&ManifestCommit {
                observed_gc_generation: 0,
                manifest,
                tag: "latest".into(),
                holder_nodes: BTreeSet::from([1]),
            });
            if repository == "two" {
                assert!(catalog.apply_attach_signature(&AttachSignature {
                    manifest_digest: original.digest.clone(),
                    signature: test_signature(),
                }));
            }
        }
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("catalog.json");
        catalog.persist_to(&path).unwrap();
        let recovered = ManifestCatalog::load_from(&path).unwrap();
        assert_eq!(recovered.manifests.len(), 3);
        for repository in ["one", "two", "three"] {
            let manifest = recovered.get_manifest_by_tag(repository, "latest").unwrap();
            assert_eq!(manifest.repository, repository);
            assert!(manifest.signature.is_some());
        }
    }

    #[test]
    fn manifest_catalog_layer_holders() {
        let mut catalog = ManifestCatalog::default();
        let m = test_manifest("myapp", "mfst1");

        catalog.apply_manifest_commit(&ManifestCommit {
            observed_gc_generation: 0,
            manifest: m.clone(),
            tag: "latest".to_string(),
            holder_nodes: BTreeSet::from([1, 2, 3]),
        });

        let holders = catalog.layer_holders(m.layers[0].digest.as_str());
        assert_eq!(holders, BTreeSet::from([1, 2, 3]));
    }

    #[test]
    fn manifest_catalog_gc_report_removes_holder() {
        let mut catalog = ManifestCatalog::default();

        // An *unreferenced* multi-holder layer (no manifest pins it), so
        // the REG7 catalogue recheck doesn't protect it and the holder
        // bookkeeping is exercised on its own.
        let orphan = test_digest("looselayer");
        catalog.apply_update_locations(&UpdateLayerLocations {
            updates: vec![(orphan.clone(), BTreeSet::from([1, 2, 3]))],
        });

        catalog.apply_gc_report(&GcReport {
            node_id: 2,
            deleted_layers: vec![orphan.clone()],
        });

        let holders = catalog.layer_holders(orphan.as_str());
        assert_eq!(holders, BTreeSet::from([1, 3]));
    }

    #[test]
    fn manifest_catalog_delete_tag_keeps_manifest_with_other_tags() {
        let mut catalog = ManifestCatalog::default();
        let m = test_manifest("myapp", "mfst1");

        catalog.apply_manifest_commit(&ManifestCommit {
            observed_gc_generation: 0,
            manifest: m.clone(),
            tag: "latest".to_string(),
            holder_nodes: BTreeSet::from([1]),
        });
        catalog.apply_manifest_commit(&ManifestCommit {
            observed_gc_generation: 0,
            manifest: m.clone(),
            tag: "v1.0".to_string(),
            holder_nodes: BTreeSet::from([1]),
        });

        catalog.apply_delete_tag(&DeleteTag {
            repository: "myapp".to_string(),
            tag: "latest".to_string(),
            deleted_at_unix_ms: 1,
        });

        assert!(catalog.get_manifest_by_tag("myapp", "latest").is_none());
        assert!(catalog.get_manifest_by_tag("myapp", "v1.0").is_some());
        assert!(catalog.get_manifest(m.digest.as_str()).is_some());
        // Still tagged, so no expiry clock.
        assert_eq!(catalog.untagged_since("myapp", &m.digest), None);
    }

    #[test]
    fn manifest_catalog_update_layer_locations() {
        let mut catalog = ManifestCatalog::default();
        let digest = test_digest("layer1");

        catalog.apply_update_locations(&UpdateLayerLocations {
            updates: vec![(digest.clone(), BTreeSet::from([1, 2]))],
        });

        assert_eq!(
            catalog.layer_holders(digest.as_str()),
            BTreeSet::from([1, 2])
        );

        // Overwrite with new set
        catalog.apply_update_locations(&UpdateLayerLocations {
            updates: vec![(digest.clone(), BTreeSet::from([3, 4]))],
        });

        assert_eq!(
            catalog.layer_holders(digest.as_str()),
            BTreeSet::from([3, 4])
        );
    }

    #[test]
    fn manifest_commit_serde_round_trip() {
        let commit = ManifestCommit {
            observed_gc_generation: 0,
            manifest: test_manifest("myapp", "mfst1"),
            tag: "latest".to_string(),
            holder_nodes: BTreeSet::from([1, 2]),
        };
        let json = serde_json::to_string(&commit).unwrap();
        let decoded: ManifestCommit = serde_json::from_str(&json).unwrap();
        assert_eq!(commit, decoded);
    }

    fn test_signature() -> ImageSignature {
        ImageSignature {
            method: SigningMethod::Keyless {
                issuer: "https://test.reliaburger.dev".to_string(),
                identity: "spiffe://test/ns/default/job/build".to_string(),
            },
            signature: "MEUCIQD...".to_string(),
            verification_material: VerificationMaterial::CertificateChain(vec![
                vec![1, 2, 3],
                vec![4, 5, 6],
            ]),
            signed_at: SystemTime::UNIX_EPOCH,
        }
    }

    #[test]
    fn image_signature_serde_round_trip() {
        let sig = test_signature();
        let json = serde_json::to_string(&sig).unwrap();
        let decoded: ImageSignature = serde_json::from_str(&json).unwrap();
        assert_eq!(sig, decoded);
    }

    #[test]
    fn signing_method_keyless_serde() {
        let method = SigningMethod::Keyless {
            issuer: "https://prod.reliaburger.dev".to_string(),
            identity: "spiffe://prod/ns/ci/job/build-api".to_string(),
        };
        let json = serde_json::to_string(&method).unwrap();
        let decoded: SigningMethod = serde_json::from_str(&json).unwrap();
        assert_eq!(method, decoded);
        assert!(json.contains("Keyless"));
    }

    #[test]
    fn signing_method_external_key_serde() {
        let method = SigningMethod::ExternalKey {
            key_id: "cosign-key-abc123".to_string(),
        };
        let json = serde_json::to_string(&method).unwrap();
        let decoded: SigningMethod = serde_json::from_str(&json).unwrap();
        assert_eq!(method, decoded);
        assert!(json.contains("ExternalKey"));
    }

    #[test]
    fn manifest_with_signature_serde() {
        let mut m = test_manifest("myapp", "mfst1");
        m.signature = Some(test_signature());
        let json = serde_json::to_string(&m).unwrap();
        let decoded: ImageManifest = serde_json::from_str(&json).unwrap();
        assert_eq!(m, decoded);
        assert!(decoded.signature.is_some());
    }

    #[test]
    fn manifest_catalog_attach_signature() {
        let mut catalog = ManifestCatalog::default();
        let m = test_manifest("myapp", "mfst1");
        catalog.apply_manifest_commit(&ManifestCommit {
            observed_gc_generation: 0,
            manifest: m.clone(),
            tag: "latest".to_string(),
            holder_nodes: BTreeSet::from([1]),
        });

        assert!(
            catalog
                .get_manifest(m.digest.as_str())
                .unwrap()
                .signature
                .is_none()
        );

        assert!(catalog.apply_attach_signature(&AttachSignature {
            manifest_digest: m.digest.clone(),
            signature: test_signature(),
        }));

        let updated = catalog.get_manifest(m.digest.as_str()).unwrap();
        assert!(updated.signature.is_some());
    }

    #[test]
    fn manifest_catalog_attach_signature_missing_manifest_reports_failure() {
        let mut catalog = ManifestCatalog::default();
        // No manifest committed — attach reports the unknown digest so
        // the state machine can refuse it (JOB7).
        let attached = catalog.apply_attach_signature(&AttachSignature {
            manifest_digest: test_digest("nonexistent"),
            signature: test_signature(),
        });
        assert!(!attached);
        assert!(catalog.manifests.is_empty());
    }

    #[test]
    fn attach_signature_serde_round_trip() {
        let attach = AttachSignature {
            manifest_digest: test_digest("mfst1"),
            signature: test_signature(),
        };
        let json = serde_json::to_string(&attach).unwrap();
        let decoded: AttachSignature = serde_json::from_str(&json).unwrap();
        assert_eq!(attach, decoded);
    }

    // -- #697: untagging, expiry, holder pruning and Lost --------------------

    fn commit_at(catalog: &mut ManifestCatalog, manifest: &ImageManifest, tag: &str, at_ms: u64) {
        let mut manifest = manifest.clone();
        manifest.pushed_at = SystemTime::UNIX_EPOCH + std::time::Duration::from_millis(at_ms);
        catalog.apply_manifest_commit(&ManifestCommit {
            observed_gc_generation: 0,
            manifest,
            tag: tag.to_string(),
            holder_nodes: BTreeSet::from([1]),
        });
    }

    /// Commit `web:v1` … `web:v<count>`, each its own image, pushed at
    /// `1000 * n` ms, so v1 is the oldest.
    fn catalogue_with_web_tags(count: usize) -> (ManifestCatalog, Vec<ImageManifest>) {
        let mut catalog = ManifestCatalog::default();
        let images: Vec<ImageManifest> = (1..=count)
            .map(|n| {
                let mut image = test_manifest("web", &format!("w{n}"));
                image.config = test_layer(&format!("cfg-w{n}"), 1024);
                image
            })
            .collect();
        for (index, image) in images.iter().enumerate() {
            let n = index + 1;
            commit_at(&mut catalog, image, &format!("v{n}"), 1000 * n as u64);
        }
        (catalog, images)
    }

    fn planned_tags(plan: &[PruneTag]) -> Vec<&str> {
        plan.iter().map(|prune| prune.tag.as_str()).collect()
    }

    fn keep(count: u32) -> std::num::NonZeroU32 {
        std::num::NonZeroU32::new(count).unwrap()
    }

    /// #2539 (#2427): a repository keeps its newest `keep_tags` tags, and
    /// retention plans the rest for untagging, oldest first. Untagging is
    /// all it does: expiry removes the image `gc_retain_days` later.
    #[test]
    fn tags_beyond_the_keep_count_are_planned_for_untagging_oldest_first() {
        let (catalog, _) = catalogue_with_web_tags(5);
        let plan = catalog.tags_beyond_keep(keep(3), 9_000, &TagPins::default());
        assert_eq!(planned_tags(&plan), vec!["v1", "v2"]);
        assert_eq!(plan[0].repository, "web");
        assert_eq!(plan[0].tagged_at_unix_ms, 1_000);
        assert_eq!(plan[0].keep, keep(3));
        assert_eq!(plan[0].pruned_at_unix_ms, 9_000);
        assert!(
            catalog
                .tags_beyond_keep(keep(5), 9_000, &TagPins::default())
                .is_empty()
        );
    }

    /// A tag's age is when it was last pushed, not when its image was:
    /// `latest` moved back onto an old image this morning is new.
    #[test]
    fn a_tag_counts_from_its_own_push_not_its_images() {
        let (mut catalog, images) = catalogue_with_web_tags(3);
        commit_at(&mut catalog, &images[0], "latest", 10_000);
        let plan = catalog.tags_beyond_keep(keep(2), 11_000, &TagPins::default());
        assert_eq!(planned_tags(&plan), vec!["v1", "v2"]);
    }

    /// Each repository counts its own tags, and digest "tags" (a push by
    /// digest) aren't tags: retention never plans them.
    #[test]
    fn retention_counts_per_repository_and_skips_digest_pushes() {
        let (mut catalog, _) = catalogue_with_web_tags(2);
        let api = test_manifest("api", "a1");
        commit_at(&mut catalog, &api, "v1", 500);
        let by_digest = test_manifest("web", "bydigest");
        commit_at(&mut catalog, &by_digest, by_digest.digest.as_str(), 100);
        let plan = catalog.tags_beyond_keep(keep(1), 9_000, &TagPins::default());
        assert_eq!(planned_tags(&plan), vec!["v1"]);
        assert_eq!(plan[0].repository, "web");
    }

    /// An app, a job or a rolling upgrade that names a tag, or pins its
    /// image by digest, keeps the tag, however old. Those tags don't count
    /// against the newest N either.
    #[test]
    fn retention_never_plans_a_tag_an_app_or_upgrade_pins() {
        let (catalog, images) = catalogue_with_web_tags(5);
        let mut pins = TagPins::default();
        // By name, through the registry's address, as a deploy may write it.
        pins.pin_image("node1:5050/web:v1");
        // By digest, as an apply stores it.
        pins.pin_image(&format!("web:v9@{}", images[1].digest.as_str()));
        // An upgrade pins blobs; a manifest that references one is kept.
        pins.pin_digest(images[2].config.digest.as_str());
        let plan = catalog.tags_beyond_keep(keep(1), 9_000, &pins);
        assert_eq!(planned_tags(&plan), vec!["v4"]);

        let mut pins = TagPins::default();
        pins.pin_image("web:v1");
        let plan = catalog.tags_beyond_keep(keep(2), 9_000, &pins);
        assert_eq!(planned_tags(&plan), vec!["v2", "v3"]);
    }

    /// A bare name means `:latest`, and only that repository's tag.
    #[test]
    fn an_image_without_a_tag_pins_latest() {
        let mut pins = TagPins::default();
        pins.pin_image("registry.example.com:5000/team/web");
        assert!(pins.pins_tag("team/web", "latest"));
        assert!(pins.pins_tag("web", "latest"));
        assert!(!pins.pins_tag("team/web", "v1"));
        assert!(!pins.pins_tag("team/api", "latest"));
    }

    /// Apply rechecks the plan: a tag pushed again, deleted, pinned since,
    /// or back among the newest N because others went, stays.
    #[test]
    fn a_planned_untagging_is_refused_when_the_tag_changed_since() {
        let (catalog, images) = catalogue_with_web_tags(4);
        let plan = catalog.tags_beyond_keep(keep(2), 9_000, &TagPins::default());
        assert_eq!(planned_tags(&plan), vec!["v1", "v2"]);
        let none = TagPins::default();

        let mut moved = catalog.clone();
        commit_at(&mut moved, &images[3], "v1", 10_000);
        assert!(moved.apply_prune_tag(&plan[0], &none).is_err());

        let mut pinned = catalog.clone();
        let mut pins = TagPins::default();
        pins.pin_image("web:v1");
        assert!(pinned.apply_prune_tag(&plan[0], &pins).is_err());

        let mut newest = catalog.clone();
        for tag in ["v3", "v4"] {
            newest.apply_delete_tag(&DeleteTag {
                repository: "web".into(),
                tag: tag.into(),
                deleted_at_unix_ms: 9_500,
            });
        }
        assert!(newest.apply_prune_tag(&plan[0], &none).is_err());

        let mut applied = catalog.clone();
        for prune in &plan {
            applied.apply_prune_tag(prune, &none).unwrap();
        }
        assert_eq!(applied.tags_for_repository("web"), vec!["v3", "v4"]);
        // Untagged, not gone: expiry takes it after `gc_retain_days`.
        assert_eq!(
            applied.untagged_since("web", &images[0].digest),
            Some(9_000)
        );
        assert!(applied.apply_prune_tag(&plan[0], &none).is_err());
    }

    fn expire(repository: &str, digest: &Digest, untagged_at_unix_ms: u64) -> ExpireManifest {
        ExpireManifest {
            repository: repository.to_string(),
            digest: digest.clone(),
            untagged_at_unix_ms,
        }
    }

    fn no_pins() -> std::collections::HashSet<String> {
        std::collections::HashSet::new()
    }

    #[test]
    fn moving_a_tag_records_untagged_at() {
        let mut catalog = ManifestCatalog::default();
        let old = test_manifest("web", "old");
        let new = test_manifest("web", "new");
        commit_at(&mut catalog, &old, "latest", 1_000);
        assert_eq!(catalog.untagged_since("web", &old.digest), None);

        commit_at(&mut catalog, &new, "latest", 5_000);

        // The time comes from the Raft entry (the new push), never from
        // the applying node's clock.
        assert_eq!(catalog.untagged_since("web", &old.digest), Some(5_000));
        assert_eq!(catalog.untagged_since("web", &new.digest), None);
        // Untagged, not gone: a pull by digest still resolves.
        assert!(
            catalog
                .get_repository_manifest("web", old.digest.as_str())
                .is_some()
        );

        // Tagging the old manifest again clears its clock.
        commit_at(&mut catalog, &old, "stable", 9_000);
        assert_eq!(catalog.untagged_since("web", &old.digest), None);
    }

    #[test]
    fn deleting_a_tag_untags_the_manifest_without_removing_it() {
        let mut catalog = ManifestCatalog::default();
        let image = test_manifest("web", "one");
        commit_at(&mut catalog, &image, "v1", 1_000);

        assert!(catalog.apply_delete_tag(&DeleteTag {
            repository: "web".into(),
            tag: "v1".into(),
            deleted_at_unix_ms: 7_000,
        }));

        assert!(catalog.get_manifest_by_tag("web", "v1").is_none());
        assert!(
            catalog
                .get_repository_manifest("web", image.digest.as_str())
                .is_some()
        );
        assert_eq!(catalog.untagged_since("web", &image.digest), Some(7_000));
        // An unknown tag reports that nothing was deleted.
        assert!(!catalog.apply_delete_tag(&DeleteTag {
            repository: "web".into(),
            tag: "v1".into(),
            deleted_at_unix_ms: 8_000,
        }));
    }

    #[test]
    fn expiry_plans_only_manifests_untagged_for_longer_than_retention() {
        let mut catalog = ManifestCatalog::default();
        let old = test_manifest("web", "old");
        let newer = test_manifest("web", "newer");
        let current = test_manifest("web", "current");
        commit_at(&mut catalog, &old, "latest", 1_000);
        commit_at(&mut catalog, &newer, "latest", 2_000);
        commit_at(&mut catalog, &current, "latest", 10_000);
        let retain = std::time::Duration::from_millis(5_000);

        let plan = catalog.expirable_manifests(12_000, retain, &no_pins());

        // `old` lost its tag at 2s (10s ago); `newer` at 10s (2s ago).
        assert_eq!(plan, vec![expire("web", &old.digest, 2_000)]);
    }

    #[test]
    fn expire_manifest_removes_it_and_unpins_its_exclusive_blobs() {
        let mut catalog = ManifestCatalog::default();
        let mut old = test_manifest("web", "old");
        old.layers = vec![test_layer("only-old", 10)];
        let current = test_manifest("web", "current");
        commit_at(&mut catalog, &old, "latest", 1_000);
        commit_at(&mut catalog, &current, "latest", 2_000);

        catalog
            .apply_expire_manifest(&expire("web", &old.digest, 2_000), &no_pins())
            .unwrap();

        assert!(
            catalog
                .get_repository_manifest("web", old.digest.as_str())
                .is_none()
        );
        assert_eq!(catalog.untagged_since("web", &old.digest), None);
        // Blobs only the expired manifest pinned leave the holder records,
        // so the last-copy guard can't keep them forever; the shared
        // config stays tracked.
        assert!(catalog.layer_holders(old.digest.as_str()).is_empty());
        assert!(
            catalog
                .layer_holders(test_digest("only-old").as_str())
                .is_empty()
        );
        assert_eq!(
            catalog.layer_holders(test_digest("cfg1").as_str()),
            BTreeSet::from([1])
        );
    }

    #[test]
    fn expire_manifest_refuses_a_manifest_referenced_by_an_app() {
        let mut catalog = ManifestCatalog::default();
        let old = test_manifest("web", "old");
        commit_at(&mut catalog, &old, "latest", 1_000);
        commit_at(&mut catalog, &test_manifest("web", "new"), "latest", 2_000);
        let pinned = std::collections::HashSet::from([old.digest.as_str().to_string()]);

        let refused = catalog
            .apply_expire_manifest(&expire("web", &old.digest, 2_000), &pinned)
            .unwrap_err();

        assert!(refused.contains("pins"), "{refused}");
        assert!(
            catalog
                .get_repository_manifest("web", old.digest.as_str())
                .is_some()
        );
        assert!(
            catalog
                .expirable_manifests(u64::MAX, std::time::Duration::ZERO, &pinned)
                .is_empty()
        );
    }

    #[test]
    fn expire_manifest_refuses_a_retagged_manifest() {
        let mut catalog = ManifestCatalog::default();
        let old = test_manifest("web", "old");
        commit_at(&mut catalog, &old, "latest", 1_000);
        commit_at(&mut catalog, &test_manifest("web", "new"), "latest", 2_000);
        let planned = expire("web", &old.digest, 2_000);
        // Retagged after the leader planned expiry …
        commit_at(&mut catalog, &old, "rollback", 3_000);
        assert!(catalog.apply_expire_manifest(&planned, &no_pins()).is_err());
        // … and untagged again: a different untagging, still refused.
        catalog.apply_delete_tag(&DeleteTag {
            repository: "web".into(),
            tag: "rollback".into(),
            deleted_at_unix_ms: 4_000,
        });
        assert!(catalog.apply_expire_manifest(&planned, &no_pins()).is_err());
        assert!(
            catalog
                .get_repository_manifest("web", old.digest.as_str())
                .is_some()
        );
    }

    #[test]
    fn expiry_keeps_the_platforms_of_a_catalogued_index() {
        let mut catalog = ManifestCatalog::default();
        commit_multi_platform(&mut catalog, "burger", "v1");
        let platform = test_digest("a1");
        // Platform manifests are pushed by digest only, so they count as
        // untagged from the moment they arrive.
        assert_eq!(catalog.untagged_since("burger", &platform), Some(0));

        let refused = catalog
            .apply_expire_manifest(&expire("burger", &platform, 0), &no_pins())
            .unwrap_err();
        assert!(refused.contains("index"), "{refused}");
        assert!(
            catalog
                .expirable_manifests(u64::MAX, std::time::Duration::ZERO, &no_pins())
                .is_empty()
        );

        // Once the index itself is untagged and expired, its platforms go too.
        catalog.apply_delete_tag(&DeleteTag {
            repository: "burger".into(),
            tag: "v1".into(),
            deleted_at_unix_ms: 1,
        });
        for _ in 0..2 {
            for planned in
                catalog.expirable_manifests(u64::MAX, std::time::Duration::ZERO, &no_pins())
            {
                catalog.apply_expire_manifest(&planned, &no_pins()).unwrap();
            }
        }
        assert!(catalog.manifests.is_empty());
        assert!(catalog.layer_locations.is_empty());
    }

    #[test]
    fn a_pinned_index_keeps_its_platform_manifests() {
        let mut catalog = ManifestCatalog::default();
        commit_multi_platform(&mut catalog, "burger", "v1");
        catalog.apply_delete_tag(&DeleteTag {
            repository: "burger".into(),
            tag: "v1".into(),
            deleted_at_unix_ms: 1,
        });
        let pinned = std::collections::HashSet::from([test_digest("1d").as_str().to_string()]);

        assert!(
            catalog
                .expirable_manifests(u64::MAX, std::time::Duration::ZERO, &pinned)
                .is_empty()
        );
    }

    #[test]
    fn decommission_removes_the_node_from_every_holder_set() {
        let mut catalog = ManifestCatalog::default();
        let image = test_manifest("web", "one");
        catalog.apply_manifest_commit(&ManifestCommit {
            observed_gc_generation: 0,
            manifest: image.clone(),
            tag: "v1".into(),
            holder_nodes: BTreeSet::from([1, 2]),
        });

        catalog.remove_node_holdings(2);

        for digest in image.referenced_digests() {
            assert_eq!(catalog.layer_holders(digest.as_str()), BTreeSet::from([1]));
        }
    }

    #[test]
    fn effective_holders_are_recorded_holders_that_are_live() {
        let mut catalog = ManifestCatalog::default();
        let image = test_manifest("web", "one");
        catalog.apply_manifest_commit(&ManifestCommit {
            observed_gc_generation: 0,
            manifest: image.clone(),
            tag: "v1".into(),
            holder_nodes: BTreeSet::from([1, 2]),
        });

        let effective = catalog.effective_holders(image.digest.as_str(), &BTreeSet::from([2, 3]));

        assert_eq!(effective, BTreeSet::from([2]));
    }

    #[test]
    fn an_image_is_lost_when_any_blob_has_no_live_holder() {
        let mut catalog = ManifestCatalog::default();
        let lost = test_manifest("web", "lost");
        let mut safe = test_manifest("api", "safe");
        safe.config = test_layer("api-cfg", 10);
        safe.layers = vec![test_layer("api-layer", 10)];
        for (manifest, tag, holder) in [(&lost, "v1", 1), (&safe, "v2", 2), (&lost, "v1-again", 1)]
        {
            catalog.apply_manifest_commit(&ManifestCommit {
                observed_gc_generation: 0,
                manifest: manifest.clone(),
                tag: tag.into(),
                holder_nodes: BTreeSet::from([holder]),
            });
        }

        assert!(catalog.lost_images(&BTreeSet::from([1, 2])).is_empty());
        assert_eq!(
            catalog.lost_images(&BTreeSet::from([2])),
            vec!["web:v1".to_string(), "web:v1-again".to_string()]
        );
    }

    #[test]
    fn an_untagged_lost_manifest_is_named_by_digest() {
        let mut catalog = ManifestCatalog::default();
        let image = test_manifest("web", "one");
        commit_at(&mut catalog, &image, "v1", 1);
        catalog.apply_delete_tag(&DeleteTag {
            repository: "web".into(),
            tag: "v1".into(),
            deleted_at_unix_ms: 2,
        });

        assert_eq!(
            catalog.lost_images(&BTreeSet::new()),
            vec![format!("web@{}", image.digest.as_str())]
        );
    }

    #[test]
    fn image_pins_are_read_from_pinned_references_only() {
        let digest = test_digest("pin");
        assert_eq!(
            image_pin_digest(&format!("web:v1@{}", digest.as_str())),
            Some(digest.as_str())
        );
        assert_eq!(
            image_pin_digest(&format!("localhost:5050/team/web@{}", digest.as_str())),
            Some(digest.as_str())
        );
        assert_eq!(image_pin_digest("web:v1"), None);
        assert_eq!(image_pin_digest("localhost:5050/web:v1"), None);
    }
}
