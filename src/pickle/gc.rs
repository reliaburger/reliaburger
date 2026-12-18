//! Garbage collection for Pickle.
//!
//! GC is two-phase (M2): a node first *nominates* deletion candidates
//! with [`gc_candidates`] — deleting nothing — then submits them to an
//! arbiter, and finally deletes only what was approved with
//! [`delete_approved`]. In cluster mode the arbiter is the Raft state
//! machine (`ManifestCatalog::apply_gc_report` runs serialised through
//! the log, so two nodes racing to delete the last two copies of a
//! layer cannot both win). Single-node mode applies the same rule to
//! its local catalog.
//!
//! GC reclaims blobs; it never decides that an *image* is gone. That is
//! expiry's job (`ManifestCatalog::apply_expire_manifest`, #697): once an
//! untagged manifest leaves the catalogue, its blobs are no longer
//! referenced and this two-phase sweep reclaims them.
//!
//! Candidate protections:
//! - Active images (running here, pinned `repo:tag@sha256:…`) are never
//!   nominated
//! - Tagged manifests' layers are never nominated
//! - Sole-copy layers are never nominated (the arbiter re-checks)
//! - Retention window: an untagged manifest's layers are kept for
//!   `retain_days` after it lost its last tag
//! - Orphan grace: untracked blobs younger than `orphan_grace` are
//!   kept — a blob mid-push has no holder entry until its manifest
//!   commits, and must not be swept out from under the upload

use std::collections::HashSet;
use std::time::{Duration, SystemTime};

use super::store::BlobStore;
use super::types::{Digest, GcReport, ManifestCatalog};

/// Configuration for garbage collection.
#[derive(Debug, Clone)]
pub struct GcConfig {
    /// Days an untagged manifest's layers are kept after it lost its last
    /// tag (`[images] gc_retain_days`).
    pub retain_days: u32,
    /// This node's ID.
    pub node_id: u64,
    /// Minimum on-disk age before an untracked (orphan) blob becomes
    /// a candidate. Protects blobs belonging to in-flight pushes.
    pub orphan_grace: Duration,
    /// Untracked blobs that must stay however old they are: the binaries of
    /// an active rolling upgrade (#2419). The Raft arbiter keeps them too;
    /// skipping them here saves the round trip.
    pub pinned_digests: HashSet<String>,
}

/// Deletion candidates nominated by [`gc_candidates`].
///
/// Nothing has been deleted at this point; the candidates must go to
/// the arbiter first.
#[derive(Debug)]
pub struct GcCandidates {
    /// Layers this node proposes to delete.
    pub candidates: Vec<Digest>,
    /// Layers skipped due to sole-copy protection.
    pub sole_copy_protected: usize,
    /// Layers skipped due to active reference.
    pub active_protected: usize,
    /// Layers skipped due to retention window.
    pub retention_protected: usize,
    /// Untracked blobs skipped because they're within the orphan grace
    /// window (likely mid-push).
    pub orphan_grace_protected: usize,
    /// Blobs skipped because they're in [`GcConfig::pinned_digests`].
    pub pinned_protected: usize,
}

impl GcCandidates {
    /// The report to submit to the arbiter, or `None` when there is
    /// nothing to nominate.
    pub fn report(&self, node_id: u64) -> Option<GcReport> {
        if self.candidates.is_empty() {
            None
        } else {
            Some(GcReport {
                node_id,
                deleted_layers: self.candidates.clone(),
            })
        }
    }
}

/// Phase 1: nominate deletion candidates. Deletes nothing.
pub fn gc_candidates(
    store: &BlobStore,
    catalog: &ManifestCatalog,
    active_images: &HashSet<String>,
    config: &GcConfig,
) -> Result<GcCandidates, super::types::PickleError> {
    let local_blobs = store.list_blobs()?;
    let now = SystemTime::now();
    let retention_cutoff = now - Duration::from_secs(config.retain_days as u64 * 86400);

    // Build the set of digests that are protected
    let mut protected_digests: HashSet<String> = HashSet::new();

    let mut sole_copy_count = 0;
    let mut active_count = 0;
    let mut retention_count = 0;
    let mut orphan_grace_count = 0;
    let mut pinned_count = 0;

    // Running instances record `repo:tag@sha256:…` (#697): compare the
    // pinned digest, and the `repo:tag` before it, separately.
    let active_digests: HashSet<&str> = active_images
        .iter()
        .filter_map(|image| super::types::image_pin_digest(image))
        .collect();
    let active_names: HashSet<&str> = active_images
        .iter()
        .map(|image| {
            image
                .rsplit_once('@')
                .map_or(image.as_str(), |(name, _)| name)
        })
        .collect();

    // Protect all layers from manifests that have tags or are actively deployed
    for manifest in catalog.manifests.values() {
        let digest_str = &manifest.digest.0;
        let is_tagged = manifest
            .tags
            .iter()
            .any(|tag| !super::types::is_digest_tag(tag));
        let is_active = active_digests.contains(digest_str.as_str())
            || active_names.contains(digest_str.as_str())
            || manifest
                .tags
                .iter()
                .any(|t| active_names.contains(format!("{}:{}", manifest.repository, t).as_str()));

        // Retention counts from when the manifest lost its last tag, not
        // from its push (#697); a manifest with no recorded untagging falls
        // back to its push time.
        let untagged_at = catalog
            .untagged_since(&manifest.repository, &manifest.digest)
            .map(|ms| SystemTime::UNIX_EPOCH + Duration::from_millis(ms))
            .unwrap_or(manifest.pushed_at);
        let within_retention = untagged_at >= retention_cutoff;

        if is_tagged || is_active || within_retention {
            // Protect everything this manifest pins, its own blob
            // included (REG1) — the catalogue must keep serving the
            // manifest bytes, not just the layers.
            for layer_digest in manifest.referenced_digests() {
                protected_digests.insert(layer_digest.0.clone());
            }
            if is_active {
                active_count += 1;
            }
            if within_retention && !is_active && !is_tagged {
                retention_count += 1;
            }
        }
    }

    let mut candidates: Vec<Digest> = Vec::new();
    for blob_digest in &local_blobs {
        if protected_digests.contains(blob_digest.as_str()) {
            continue;
        }
        if config.pinned_digests.contains(blob_digest.as_str()) {
            pinned_count += 1;
            continue;
        }

        let holders = catalog
            .holders(blob_digest.as_str())
            .filter(|holders| !holders.is_empty());
        let Some(holders) = holders else {
            // Untracked blob: an orphan, unless it's a push still in
            // flight — its manifest hasn't committed yet, so give it a
            // grace window before nominating.
            if blob_age(store, blob_digest, now) < config.orphan_grace {
                orphan_grace_count += 1;
                continue;
            }
            candidates.push(blob_digest.clone());
            continue;
        };
        if holders.len() == 1 && holders.contains(&config.node_id) {
            // This node owns the sole advertised copy: never nominate. The arbiter re-checks this
            // authoritatively; skipping here just avoids pointless
            // round-trips.
            sole_copy_count += 1;
            continue;
        }

        candidates.push(blob_digest.clone());
    }

    Ok(GcCandidates {
        candidates,
        sole_copy_protected: sole_copy_count,
        active_protected: active_count,
        retention_protected: retention_count,
        orphan_grace_protected: orphan_grace_count,
        pinned_protected: pinned_count,
    })
}

/// Every digest currently pinned by a manifest in `catalog` (each
/// manifest's own bytes included), for the delete-time re-check.
pub fn referenced_digests(catalog: &ManifestCatalog) -> HashSet<String> {
    let mut referenced = HashSet::new();
    for manifest in catalog.manifests.values() {
        for digest in manifest.referenced_digests() {
            referenced.insert(digest.0.clone());
        }
    }
    referenced
}

/// Phase 2: physically delete the blobs the arbiter approved, skipping any
/// that have become referenced since.
///
/// The approval is a snapshot in time. Between arbitration and this delete a
/// client can re-reference an about-to-be-deleted orphan via the standard
/// docker push dedup — `HEAD` the blob → 200 → skip the upload → `PUT` a
/// manifest that pins it — and the commit lands because the blob is still on
/// disk. Deleting it then would leave the catalogue pointing at a blob that
/// exists nowhere, 404-ing every deploy of that image. Re-check the live
/// reference set (`referenced`, taken immediately before this call) per blob
/// and skip anything now pinned.
///
/// Per-blob delete failures are logged and skipped — a blob that fails to
/// delete stays on disk and gets re-nominated next sweep.
pub fn delete_approved(
    store: &BlobStore,
    approved: &[Digest],
    referenced: &HashSet<String>,
) -> Vec<Digest> {
    let mut deleted = Vec::new();
    for digest in approved {
        if referenced.contains(digest.as_str()) {
            crate::diag!("gc: keeping blob {digest}: re-referenced since GC approval");
            continue;
        }
        match store.delete_blob(digest) {
            Ok(()) => deleted.push(digest.clone()),
            Err(e) => crate::diag!("gc: failed to delete blob {digest}: {e}"),
        }
    }
    deleted
}

/// On-disk age of a blob; zero when unknown (treated as brand new,
/// i.e. protected by the orphan grace window).
fn blob_age(store: &BlobStore, digest: &Digest, now: SystemTime) -> Duration {
    std::fs::metadata(store.blob_path(digest))
        .and_then(|m| m.modified())
        .ok()
        .and_then(|modified| now.duration_since(modified).ok())
        .unwrap_or(Duration::ZERO)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pickle::types::{ImageManifest, LayerDescriptor, ManifestCatalog, ManifestCommit};
    use std::collections::BTreeSet;

    fn test_digest(suffix: &str) -> Digest {
        crate::pickle::store::compute_sha256(suffix.as_bytes())
    }

    fn test_layer(suffix: &str) -> LayerDescriptor {
        LayerDescriptor {
            digest: test_digest(suffix),
            size: 1024,
            media_type: "application/vnd.oci.image.layer.v1.tar+gzip".to_string(),
            platform: None,
        }
    }

    fn test_manifest(repo: &str, digest_suffix: &str, pushed_at: SystemTime) -> ImageManifest {
        ImageManifest {
            digest: test_digest(digest_suffix),
            config: test_layer(&format!("cfg-{digest_suffix}")),
            layers: vec![test_layer(&format!("layer-{digest_suffix}"))],
            repository: repo.to_string(),
            tags: BTreeSet::new(),
            total_size: 2048,
            pushed_at,
            pushed_by: 1,
            signature: None,
        }
    }

    fn write_fake_blob(store: &BlobStore, digest: &Digest) {
        let path = store.blob_path(digest);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"data").unwrap();
    }

    fn default_config() -> GcConfig {
        GcConfig {
            retain_days: 0, // No retention for tests
            node_id: 1,
            orphan_grace: Duration::ZERO, // fresh test blobs are eligible
            pinned_digests: HashSet::new(),
        }
    }

    /// #2419: the binary of a rolling upgrade is a bare blob no manifest
    /// tracks, fetched by each node only when its turn comes. While the
    /// upgrade runs it is pinned, however old the file is; once the upgrade
    /// has gone it is an ordinary orphan and is collected.
    #[test]
    fn gc_keeps_the_binary_of_an_upgrade_that_is_still_running() {
        let dir = tempfile::tempdir().unwrap();
        let store = BlobStore::new(dir.path());
        let catalog = ManifestCatalog::default();
        let binary = test_digest("bun-binary");
        write_fake_blob(&store, &binary);

        let mut running = default_config();
        running.pinned_digests = HashSet::from([binary.0.clone()]);
        let result = gc_candidates(&store, &catalog, &HashSet::new(), &running).unwrap();
        assert!(result.candidates.is_empty());
        assert_eq!(result.pinned_protected, 1);

        let finished = default_config();
        let result = gc_candidates(&store, &catalog, &HashSet::new(), &finished).unwrap();
        assert_eq!(result.candidates, vec![binary]);
    }

    #[test]
    fn candidates_nominate_unreferenced_blob_without_deleting() {
        let dir = tempfile::tempdir().unwrap();
        let store = BlobStore::new(dir.path());
        let catalog = ManifestCatalog::default();

        // Write an orphan blob (not in any manifest)
        let orphan = test_digest("orphan1");
        write_fake_blob(&store, &orphan);

        let result = gc_candidates(&store, &catalog, &HashSet::new(), &default_config()).unwrap();
        assert_eq!(result.candidates.len(), 1);
        // Phase 1 never touches disk.
        assert!(store.has_blob(&orphan));

        // Phase 2 deletes only what was approved.
        let deleted = delete_approved(&store, &result.candidates, &HashSet::new());
        assert_eq!(deleted.len(), 1);
        assert!(!store.has_blob(&orphan));
    }

    #[test]
    fn delete_approved_skips_a_blob_re_referenced_since_approval() {
        let dir = tempfile::tempdir().unwrap();
        let store = BlobStore::new(dir.path());

        // Two blobs approved for deletion while orphans.
        let re_referenced = test_digest("re-referenced");
        let still_orphan = test_digest("still-orphan");
        write_fake_blob(&store, &re_referenced);
        write_fake_blob(&store, &still_orphan);
        let approved = vec![re_referenced.clone(), still_orphan.clone()];

        // Between arbitration and delete, a manifest_put re-referenced the
        // first blob (standard push dedup), so it is now in the live set.
        let referenced = HashSet::from([re_referenced.0.clone()]);

        let deleted = delete_approved(&store, &approved, &referenced);

        assert_eq!(
            deleted,
            vec![still_orphan.clone()],
            "only the true orphan is deleted"
        );
        assert!(
            store.has_blob(&re_referenced),
            "a blob re-referenced since approval must survive, not 404 its image"
        );
        assert!(!store.has_blob(&still_orphan));
    }

    #[test]
    fn referenced_digests_collects_every_manifest_pin() {
        let mut catalog = ManifestCatalog::default();
        let manifest = test_manifest("myapp", "m1", SystemTime::UNIX_EPOCH);
        let pinned: Vec<String> = manifest
            .referenced_digests()
            .iter()
            .map(|d| d.0.clone())
            .collect();
        catalog.apply_manifest_commit(&ManifestCommit {
            observed_gc_generation: 0,
            manifest,
            tag: "latest".to_string(),
            holder_nodes: BTreeSet::from([1]),
        });

        let referenced = referenced_digests(&catalog);
        for digest in pinned {
            assert!(referenced.contains(&digest), "missing {digest}");
        }
    }

    #[test]
    fn fresh_orphans_are_protected_by_the_grace_window() {
        let dir = tempfile::tempdir().unwrap();
        let store = BlobStore::new(dir.path());
        let catalog = ManifestCatalog::default();

        // A blob mid-push: on disk, no holder entry yet, seconds old.
        let inflight = test_digest("inflight1");
        write_fake_blob(&store, &inflight);

        let config = GcConfig {
            orphan_grace: Duration::from_secs(3600),
            ..default_config()
        };
        let result = gc_candidates(&store, &catalog, &HashSet::new(), &config).unwrap();
        assert!(result.candidates.is_empty());
        assert_eq!(result.orphan_grace_protected, 1);
        assert!(store.has_blob(&inflight));
    }

    /// REG1: the manifest's own blob is part of the image. Before the
    /// fix it was never in the protected set (only config + layers
    /// were), so after the orphan grace window GC deleted it and the
    /// catalogue pointed at a 404.
    #[test]
    fn gc_never_nominates_a_catalogued_manifests_own_blob() {
        let dir = tempfile::tempdir().unwrap();
        let store = BlobStore::new(dir.path());
        let mut catalog = ManifestCatalog::default();

        let manifest = test_manifest("myapp", "m1", SystemTime::UNIX_EPOCH);
        for d in manifest.referenced_digests() {
            write_fake_blob(&store, d);
        }
        let manifest_digest = manifest.digest.clone();

        catalog.apply_manifest_commit(&ManifestCommit {
            observed_gc_generation: 0,
            manifest,
            tag: "latest".to_string(),
            holder_nodes: BTreeSet::from([1, 2]),
        });
        // Simulate a catalogue persisted before the fix: no holder
        // entry for the manifest blob, so it looks like an orphan.
        catalog
            .layer_locations
            .retain(|d, _| d != manifest_digest.as_str());

        let result = gc_candidates(&store, &catalog, &HashSet::new(), &default_config()).unwrap();
        assert!(
            !result.candidates.contains(&manifest_digest),
            "a tagged manifest's own blob must never be nominated"
        );
    }

    #[test]
    fn gc_protects_tagged_manifest_layers() {
        let dir = tempfile::tempdir().unwrap();
        let store = BlobStore::new(dir.path());
        let mut catalog = ManifestCatalog::default();

        let manifest = test_manifest("myapp", "m1", SystemTime::UNIX_EPOCH);
        for d in manifest.all_digests() {
            write_fake_blob(&store, d);
        }

        catalog.apply_manifest_commit(&ManifestCommit {
            observed_gc_generation: 0,
            manifest,
            tag: "latest".to_string(),
            holder_nodes: BTreeSet::from([1, 2]),
        });

        let result = gc_candidates(&store, &catalog, &HashSet::new(), &default_config()).unwrap();
        assert!(result.candidates.is_empty());
    }

    #[test]
    fn gc_protects_active_deployment_images() {
        let dir = tempfile::tempdir().unwrap();
        let store = BlobStore::new(dir.path());
        let mut catalog = ManifestCatalog::default();

        let manifest = test_manifest("myapp", "m1", SystemTime::UNIX_EPOCH);
        for d in manifest.all_digests() {
            write_fake_blob(&store, d);
        }

        catalog.apply_manifest_commit(&ManifestCommit {
            observed_gc_generation: 0,
            manifest,
            tag: "latest".to_string(),
            holder_nodes: BTreeSet::from([1, 2]),
        });

        // Mark as actively deployed
        let active = HashSet::from(["myapp:latest".to_string()]);

        let result = gc_candidates(&store, &catalog, &active, &default_config()).unwrap();
        assert!(result.candidates.is_empty());
        assert!(result.active_protected > 0);
    }

    /// #697: running instances record `repo:tag@sha256:…`. Comparing that
    /// string with `repo:tag` or a bare digest never matched, so a running
    /// image whose tag had moved on had no active protection at all.
    #[test]
    fn active_image_pinned_by_digest_is_protected() {
        let dir = tempfile::tempdir().unwrap();
        let store = BlobStore::new(dir.path());
        let mut catalog = ManifestCatalog::default();
        let manifest = test_manifest("myapp", "m1", SystemTime::UNIX_EPOCH);
        for d in manifest.referenced_digests() {
            write_fake_blob(&store, d);
        }
        let pinned = format!("myapp:latest@{}", manifest.digest.as_str());
        catalog.apply_manifest_commit(&ManifestCommit {
            observed_gc_generation: 0,
            manifest,
            tag: "latest".to_string(),
            holder_nodes: BTreeSet::from([1, 2]),
        });
        // The tag moved on long ago; the instance still runs the old digest.
        catalog.apply_delete_tag(&crate::pickle::types::DeleteTag {
            repository: "myapp".into(),
            tag: "latest".into(),
            deleted_at_unix_ms: 1,
        });

        let active = HashSet::from([pinned]);
        let result = gc_candidates(&store, &catalog, &active, &default_config()).unwrap();

        assert!(result.candidates.is_empty(), "{:?}", result.candidates);
        assert_eq!(result.active_protected, 1);
    }

    /// #697: retention counts from when the manifest lost its tag, not from
    /// its push. An image pushed long ago and untagged just now stays.
    #[test]
    fn retention_counts_from_untagging_not_from_the_push() {
        let dir = tempfile::tempdir().unwrap();
        let store = BlobStore::new(dir.path());
        let mut catalog = ManifestCatalog::default();
        let manifest = test_manifest("myapp", "m1", SystemTime::UNIX_EPOCH);
        for d in manifest.referenced_digests() {
            write_fake_blob(&store, d);
        }
        catalog.apply_manifest_commit(&ManifestCommit {
            observed_gc_generation: 0,
            manifest,
            tag: "latest".to_string(),
            holder_nodes: BTreeSet::from([1, 2]),
        });
        catalog.apply_delete_tag(&crate::pickle::types::DeleteTag {
            repository: "myapp".into(),
            tag: "latest".into(),
            deleted_at_unix_ms: crate::pickle::types::unix_millis(SystemTime::now()),
        });
        let config = GcConfig {
            retain_days: 7,
            ..default_config()
        };

        let result = gc_candidates(&store, &catalog, &HashSet::new(), &config).unwrap();

        assert!(result.candidates.is_empty(), "{:?}", result.candidates);
        assert_eq!(result.retention_protected, 1);
    }

    #[test]
    fn gc_protects_sole_copy() {
        let dir = tempfile::tempdir().unwrap();
        let store = BlobStore::new(dir.path());
        let mut catalog = ManifestCatalog::default();

        let orphan = test_digest("sole1");
        write_fake_blob(&store, &orphan);

        // Set up layer_locations: only this node holds it
        catalog.apply_update_locations(&crate::pickle::types::UpdateLayerLocations {
            updates: vec![(orphan.clone(), BTreeSet::from([1]))],
        });

        let result = gc_candidates(&store, &catalog, &HashSet::new(), &default_config()).unwrap();
        assert!(result.candidates.is_empty());
        assert_eq!(result.sole_copy_protected, 1);
        assert!(store.has_blob(&orphan));
    }

    #[test]
    fn gc_nominates_an_extra_copy_after_its_holder_was_retired() {
        let dir = tempfile::tempdir().unwrap();
        let store = BlobStore::new(dir.path());
        let mut catalog = ManifestCatalog::default();
        let digest = test_digest("extra1");
        write_fake_blob(&store, &digest);
        catalog.apply_update_locations(&crate::pickle::types::UpdateLayerLocations {
            updates: vec![(digest.clone(), BTreeSet::from([2]))],
        });
        let result = gc_candidates(&store, &catalog, &HashSet::new(), &default_config()).unwrap();
        assert_eq!(result.candidates, vec![digest]);
        assert_eq!(result.sole_copy_protected, 0);
    }

    #[test]
    fn gc_nominates_multi_holder_unreferenced() {
        let dir = tempfile::tempdir().unwrap();
        let store = BlobStore::new(dir.path());
        let mut catalog = ManifestCatalog::default();

        let orphan = test_digest("multi1");
        write_fake_blob(&store, &orphan);

        // Two nodes hold this layer
        catalog.apply_update_locations(&crate::pickle::types::UpdateLayerLocations {
            updates: vec![(orphan.clone(), BTreeSet::from([1, 2]))],
        });

        let result = gc_candidates(&store, &catalog, &HashSet::new(), &default_config()).unwrap();
        assert_eq!(result.candidates.len(), 1);
        // Still on disk until the arbiter approves.
        assert!(store.has_blob(&orphan));
    }

    #[test]
    fn gc_report_contains_nominated_layers() {
        let dir = tempfile::tempdir().unwrap();
        let store = BlobStore::new(dir.path());
        let mut catalog = ManifestCatalog::default();

        let orphan = test_digest("report1");
        write_fake_blob(&store, &orphan);

        // Multiple holders so sole-copy doesn't protect
        catalog.apply_update_locations(&crate::pickle::types::UpdateLayerLocations {
            updates: vec![(orphan.clone(), BTreeSet::from([1, 2]))],
        });

        let result = gc_candidates(&store, &catalog, &HashSet::new(), &default_config()).unwrap();
        let report = result.report(1).unwrap();
        assert_eq!(report.node_id, 1);
        assert_eq!(report.deleted_layers.len(), 1);
    }

    #[test]
    fn gc_protects_within_retention_window() {
        let dir = tempfile::tempdir().unwrap();
        let store = BlobStore::new(dir.path());
        let mut catalog = ManifestCatalog::default();

        // Manifest pushed "now" with 7-day retention
        let manifest = test_manifest("myapp", "m1", SystemTime::now());
        for d in manifest.all_digests() {
            write_fake_blob(&store, d);
        }

        // A manifest that exists but has no tags and is recent.
        catalog.manifests.insert(
            format!("{}@{}", manifest.repository, manifest.digest.as_str()),
            manifest.clone(),
        );

        let config = GcConfig {
            retain_days: 7,
            ..default_config()
        };
        let result = gc_candidates(&store, &catalog, &HashSet::new(), &config).unwrap();
        // Layers from the recently pushed manifest should be protected
        assert!(result.candidates.is_empty());
    }

    #[test]
    fn gc_empty_store_is_noop() {
        let dir = tempfile::tempdir().unwrap();
        let store = BlobStore::new(dir.path());
        let catalog = ManifestCatalog::default();

        let result = gc_candidates(&store, &catalog, &HashSet::new(), &default_config()).unwrap();
        assert!(result.candidates.is_empty());
        assert!(result.report(1).is_none());
    }
}
