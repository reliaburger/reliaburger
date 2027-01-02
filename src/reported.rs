//! A value in an answer that this release may be unable to read (#3485).
//!
//! An answer comes from another node, or from a cluster this `relish` wasn't
//! built with. One value in it that doesn't decode mustn't cost the rest of
//! the answer, and must never pass for "nothing is wrong".

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::meat::types::{UnplacedReason, Unschedulable};

/// A value in an answer: the value, or the JSON it came as when it doesn't
/// decode as a `T`.
///
/// The council stores some of the same types and has to refuse what it
/// doesn't know, so they have no arm of their own for it. An answer is read
/// one value at a time instead: one app's new reason mustn't make every app's
/// row unreadable.
///
/// `Unknown` says only that this release can't read the value. It may be one
/// that a later release added, or one that's malformed;
/// [`why_unreadable`](Self::why_unreadable) tells which.
///
/// # What it must not wrap
///
/// Anything a reader acts on without checking for `Unknown`. The wrapper
/// turns a loud failure into a quiet one, so the reader has to ask. This is
/// the mistake:
///
/// ```text
/// let volumes = answer.volumes.known().unwrap_or_default();
/// ```
///
/// A list that couldn't be read is now an empty list, and whoever reads it
/// concludes that there's nothing there, or that it's safe to delete.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Reported<T> {
    /// A value this release can read.
    Known(T),
    /// One it can't, as it came.
    Unknown(serde_json::Value),
}

/// [`Unschedulable`] as an answer has it.
pub type ReportedShortfall = Unschedulable<Reported<UnplacedReason>>;

impl<T> Reported<T> {
    /// The value, if this release can read it. A caller decides what `None`
    /// means for it, and "nothing there" is never what it means.
    pub fn known(self) -> Option<T> {
        match self {
            Self::Known(value) => Some(value),
            Self::Unknown(_) => None,
        }
    }
}

impl<T: DeserializeOwned> Reported<T> {
    /// Why an `Unknown` value doesn't decode, or `None` for a known one.
    /// Reading the answer throws the error away, so this decodes again.
    pub fn why_unreadable(&self) -> Option<serde_json::Error> {
        match self {
            Self::Known(_) => None,
            Self::Unknown(value) => T::deserialize(value).err(),
        }
    }
}

impl<T> From<T> for Reported<T> {
    fn from(value: T) -> Self {
        Self::Known(value)
    }
}

impl<T: std::fmt::Display> std::fmt::Display for Reported<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let value = match self {
            Self::Known(value) => return value.fmt(f),
            Self::Unknown(value) => value,
        };
        // A plain enum value is its name; one with fields is an object with
        // its name as the only key.
        let name = value.as_str().or_else(|| {
            let fields = value.as_object().filter(|fields| fields.len() == 1)?;
            fields.keys().next().map(String::as_str)
        });
        match name {
            Some(name) => write!(f, "a value this release can't read ({name})"),
            None => f.write_str("a value this release can't read"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::meat::quota::QuotaError;

    fn read<T: DeserializeOwned>(json: serde_json::Value) -> Reported<T> {
        serde_json::from_value(json).unwrap()
    }

    #[test]
    fn a_value_this_release_knows_reads_and_writes_as_itself() {
        let json = serde_json::json!("no_room");
        let value: Reported<UnplacedReason> = read(json.clone());
        assert_eq!(value, Reported::Known(UnplacedReason::NoRoom));
        assert!(value.why_unreadable().is_none());
        assert_eq!(value.to_string(), UnplacedReason::NoRoom.to_string());
        assert_eq!(serde_json::to_value(&value).unwrap(), json);
        assert_eq!(value.known(), Some(UnplacedReason::NoRoom));
    }

    /// A word a later release added: unreadable here, and kept as it came.
    #[test]
    fn a_new_value_is_unknown_and_says_it_isnt_one_of_ours() {
        let json = serde_json::json!("no_gpu_driver");
        let value: Reported<UnplacedReason> = read(json.clone());
        assert_eq!(value, Reported::Unknown(json.clone()));
        let why = value.why_unreadable().unwrap().to_string();
        assert!(why.contains("unknown variant `no_gpu_driver`"), "{why}");
        assert_eq!(
            value.to_string(),
            "a value this release can't read (no_gpu_driver)"
        );
        assert_eq!(serde_json::to_value(&value).unwrap(), json);
        assert_eq!(value.known(), None);
    }

    /// A value of ours that's malformed is unreadable too, so the words don't
    /// say that the other side is newer. The reason says what's wrong.
    #[test]
    fn a_malformed_value_is_unknown_and_says_what_is_wrong_with_it() {
        let limit = serde_json::json!({
            "MaxAppsExceeded": { "namespace": "prod", "current": 3, "limit": "three" }
        });
        let value: Reported<QuotaError> = read(limit);
        let why = value.why_unreadable().unwrap().to_string();
        assert!(why.contains("invalid type: string \"three\""), "{why}");
        let words = value.to_string();
        assert_eq!(words, "a value this release can't read (MaxAppsExceeded)");

        let missing: Reported<QuotaError> =
            read(serde_json::json!({ "MaxAppsExceeded": { "namespace": "prod" } }));
        let why = missing.why_unreadable().unwrap().to_string();
        assert!(why.contains("missing field `current`"), "{why}");

        // Nothing in these is a name.
        for json in [serde_json::json!(7), serde_json::json!({ "a": 1, "b": 2 })] {
            let value: Reported<QuotaError> = read(json);
            assert!(value.why_unreadable().is_some());
            assert_eq!(value.to_string(), "a value this release can't read");
        }
    }
}
