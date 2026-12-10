//! An app's revision: a SHA-256 over its stored spec and its stopped flag.
//!
//! It's how a proposal notices that someone else changed an app. A proposal
//! applies only while every touched app's revision still equals its
//! `before` one, and an undo only while it equals the `after` one. We don't
//! add a per-app version counter, because the hash needs no bookkeeping on
//! any of the existing write paths: it's computed from what's stored.
//!
//! Readers never see that revision. It hashes the raw spec, and a reader
//! already sees every other byte of it in the redacted spec read, so its
//! prefix would let them test guesses at a weak secret offline (#2865).
//! What they see is [`shown_revision`], the same hash over the spec with
//! every value the strictest spec read hides taken out.

use sha2::Digest;

use crate::config::app::AppSpec;
use crate::council::types::DesiredState;
use crate::meat::AppId;

/// The revision of `spec` (`None`: the app doesn't exist) with `stopped`,
/// in hex.
///
/// The spec is serialised with `serde_json`, as the snapshot does. Every
/// map inside `AppSpec` is a `BTreeMap`, so the bytes, and the hash, are
/// the same on every node.
pub fn revision_of(spec: Option<&AppSpec>, stopped: bool) -> String {
    // Serialising plain data can't fail; an empty buffer would still hash
    // the same everywhere.
    let bytes = serde_json::to_vec(&(spec, stopped)).unwrap_or_default();
    hex::encode(sha2::Sha256::digest(bytes))
}

/// The revision a reader is shown for `spec` with `stopped`: 12 hex
/// digits of [`revision_of`] the spec redacted as `[security]
/// spec_redaction = "all"` redacts it (#2865).
///
/// It covers nothing a reader can't already see, so it can't confirm a
/// guess at a hidden value: two specs that differ only in a secret show
/// the same revision. The strictest mode, not the node's, keeps it the same
/// on every node and in the summaries the council stores, whichever node
/// built them.
pub fn shown_revision(spec: Option<&AppSpec>, stopped: bool) -> String {
    let redacted = spec.map(|spec| {
        let mut redactions = crate::bun::spec_read::Redactions::default();
        crate::bun::spec_read::redact_spec(
            spec,
            "spec",
            crate::bun::spec_read::SpecRedaction::All,
            &mut redactions,
        )
    });
    revision_of(redacted.as_ref(), stopped)
        .chars()
        .take(12)
        .collect()
}

/// The revision of an app that doesn't exist.
pub fn absent_revision() -> String {
    revision_of(None, false)
}

/// `app`'s revision in `desired` now.
pub fn current_revision(desired: &DesiredState, app: &AppId) -> String {
    let spec = desired.apps.get(app);
    let stopped = spec.is_some() && desired.stopped_apps.contains(app);
    revision_of(spec, stopped)
}

/// `app` as `desired` holds it now.
pub fn current_app(desired: &DesiredState, app: &AppId) -> super::types::AppRevision {
    let spec = desired.apps.get(app).cloned();
    let stopped = spec.is_some() && desired.stopped_apps.contains(app);
    super::types::AppRevision::new(spec, stopped)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(image: &str) -> AppSpec {
        toml::from_str(&format!("image = {image:?}")).unwrap()
    }

    #[test]
    fn identical_specs_hash_the_same() {
        assert_eq!(
            revision_of(Some(&spec("web:1")), false),
            revision_of(Some(&spec("web:1")), false)
        );
    }

    #[test]
    fn any_field_change_and_the_stopped_flag_change_the_hash() {
        let base = revision_of(Some(&spec("web:1")), false);
        assert_ne!(base, revision_of(Some(&spec("web:2")), false));
        assert_ne!(base, revision_of(Some(&spec("web:1")), true));
        let mut scaled = spec("web:1");
        scaled.replicas = crate::config::Replicas::Fixed(5);
        assert_ne!(base, revision_of(Some(&scaled), false));
        assert_ne!(base, absent_revision());
    }

    fn with_env(key: &str, value: &str) -> AppSpec {
        toml::from_str(&format!("image = \"web:1\"\n[env]\n{key} = {value:?}")).unwrap()
    }

    /// #2865: a reader sees the redacted spec, so a hash over the raw one
    /// let them test guesses at a weak secret offline. Two specs that
    /// differ only in a secret value show the same revision, so the shown
    /// revision says nothing about the value, while the internal revision
    /// still tells them apart for conflict detection.
    #[test]
    fn specs_differing_only_in_a_secret_show_the_same_revision() {
        for key in ["DB_PASSWORD", "PIN"] {
            let real = with_env(key, "1234");
            let guess = with_env(key, "0000");
            assert_eq!(
                shown_revision(Some(&real), false),
                shown_revision(Some(&guess), false),
                "{key}"
            );
            assert_ne!(
                revision_of(Some(&real), false),
                revision_of(Some(&guess), false),
                "{key}"
            );
        }
    }

    /// The shown revision isn't the internal one cut short: those 12 hex
    /// digits are the oracle.
    #[test]
    fn the_shown_revision_is_not_a_prefix_of_the_internal_one() {
        let spec = with_env("DB_PASSWORD", "hunter2");
        let shown = shown_revision(Some(&spec), false);
        assert_eq!(shown.len(), 12);
        assert!(shown.chars().all(|c| c.is_ascii_hexdigit()));
        assert!(!revision_of(Some(&spec), false).starts_with(&shown));
    }

    #[test]
    fn a_visible_change_or_the_stopped_flag_changes_the_shown_revision() {
        let base = shown_revision(Some(&spec("web:1")), false);
        assert_eq!(base, shown_revision(Some(&spec("web:1")), false));
        assert_ne!(base, shown_revision(Some(&spec("web:2")), false));
        assert_ne!(base, shown_revision(Some(&spec("web:1")), true));
        assert_ne!(base, shown_revision(None, false));
    }

    /// A compacted proposal has dropped its specs, so there's nothing safe
    /// to show: an empty revision, not the internal one.
    #[test]
    fn a_dropped_spec_shows_an_empty_revision() {
        let mut end = crate::proposal::types::AppRevision::new(Some(spec("web:1")), false);
        assert_eq!(end.shown(), shown_revision(Some(&spec("web:1")), false));
        end.spec = None;
        assert_eq!(end.shown(), "");
        let absent = crate::proposal::types::AppRevision::new(None, false);
        assert_eq!(absent.shown(), shown_revision(None, false));
    }

    #[test]
    fn a_stopped_flag_on_a_missing_app_is_ignored() {
        let mut desired = DesiredState::default();
        let web = AppId::new("web", "shop");
        desired.stopped_apps.insert(web.clone());
        assert_eq!(current_revision(&desired, &web), absent_revision());
        assert!(!current_app(&desired, &web).exists());
    }
}
