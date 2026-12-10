//! A change to an app's `env` made without its manifest (#2858): keys to
//! set and keys to unset. `relish set env` applies one at once, and
//! `relish agent propose set-env` asks a person to approve one; both check
//! it here, so the two can't disagree about what an environment can hold.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::app::AppSpec;
use super::types::EnvValue;

/// The longest key a change may name, in bytes. Real names are a few dozen.
pub const MAX_KEY_BYTES: usize = 256;

/// The most keys one change may set and unset together.
pub const MAX_KEYS: usize = 100;

/// The longest value a change may set, in bytes: Linux refuses a single
/// `KEY=VALUE` string longer than 128 KiB (`MAX_ARG_STRLEN`) at `execve`.
pub const MAX_VALUE_BYTES: usize = 128 * 1024;

/// Keys to set and keys to unset in one app's `env`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EnvChange {
    /// Keys to add or change, with their new values. A value is read the
    /// way a manifest's is: `ENC[AGE:...]` stays ciphertext and
    /// `PROVIDER[...]` a reference.
    #[serde(default)]
    pub set: BTreeMap<String, EnvValue>,
    /// Keys to remove. One that isn't set is left alone.
    #[serde(default)]
    pub unset: Vec<String>,
}

/// Why an [`EnvChange`] can't be made. The messages name keys, never a
/// value: a value may be a secret.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EnvChangeError {
    /// Nothing to set or unset.
    #[error("name at least one key to set or unset")]
    Empty,
    /// More than [`MAX_KEYS`] keys.
    #[error("a change may name at most {MAX_KEYS} keys; split it, or put them in the app's file")]
    TooManyKeys,
    /// A key no environment variable can have.
    #[error(
        "{0:?} can't be an environment variable's name: it must be 1 to {MAX_KEY_BYTES} bytes, \
         with no `=` and no NUL"
    )]
    BadKey(String),
    /// A value no environment variable can hold.
    #[error(
        "the value for {0} can't be an environment variable's value: it must be at most \
         {MAX_VALUE_BYTES} bytes, with no NUL"
    )]
    BadValue(String),
    /// A key both set and unset.
    #[error("{0} is both set and unset; name it once")]
    SetAndUnset(String),
}

impl EnvChange {
    /// Whether the change can be made to any app: at least one key and at
    /// most [`MAX_KEYS`], each a name and each value one an environment can
    /// hold, and no key both set and unset.
    pub fn check(&self) -> Result<(), EnvChangeError> {
        if self.set.is_empty() && self.unset.is_empty() {
            return Err(EnvChangeError::Empty);
        }
        if self.set.len() + self.unset.len() > MAX_KEYS {
            return Err(EnvChangeError::TooManyKeys);
        }
        if let Some(key) = self
            .set
            .keys()
            .chain(&self.unset)
            .find(|key| !is_env_name(key))
        {
            return Err(EnvChangeError::BadKey(key.clone()));
        }
        if let Some((key, _)) = self.set.iter().find(|(_, value)| {
            let value = value.as_str();
            value.len() > MAX_VALUE_BYTES || value.contains('\0')
        }) {
            return Err(EnvChangeError::BadValue(key.clone()));
        }
        if let Some(key) = self.unset.iter().find(|key| self.set.contains_key(*key)) {
            return Err(EnvChangeError::SetAndUnset(key.clone()));
        }
        Ok(())
    }

    /// The keys it sets, in order.
    pub fn set_keys(&self) -> Vec<&str> {
        self.set.keys().map(String::as_str).collect()
    }

    /// The keys it unsets, sorted, each once.
    pub fn unset_keys(&self) -> Vec<&str> {
        let mut keys: Vec<&str> = self.unset.iter().map(String::as_str).collect();
        keys.sort_unstable();
        keys.dedup();
        keys
    }

    /// Make the change to `spec`'s env. Call [`EnvChange::check`] first.
    pub fn apply_to(&self, spec: &mut AppSpec) {
        for key in &self.unset {
            spec.env.remove(key);
        }
        spec.env.extend(
            self.set
                .iter()
                .map(|(key, value)| (key.clone(), value.clone())),
        );
    }
}

/// Whether `key` can name an environment variable: `execve` takes
/// `KEY=VALUE` strings ending in NUL, so a name can't be empty or hold
/// either, and [`MAX_KEY_BYTES`] keeps it a name.
fn is_env_name(key: &str) -> bool {
    !key.is_empty() && key.len() <= MAX_KEY_BYTES && !key.contains(['=', '\0'])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn change(set: &[(&str, &str)], unset: &[&str]) -> EnvChange {
        EnvChange {
            set: set
                .iter()
                .map(|(key, value)| (key.to_string(), EnvValue::Plain(value.to_string())))
                .collect(),
            unset: unset.iter().map(|key| key.to_string()).collect(),
        }
    }

    #[test]
    fn a_change_sets_and_unsets_keys_and_keeps_the_rest() {
        let mut spec: AppSpec =
            toml::from_str("image = \"web:1\"\n[env]\nKEEP = \"1\"\nDROP = \"2\"\n").unwrap();
        let change = change(&[("POOL_SIZE", "12"), ("KEEP", "3")], &["DROP", "ABSENT"]);
        change.check().unwrap();
        change.apply_to(&mut spec);
        let env: Vec<(&str, &str)> = spec
            .env
            .iter()
            .map(|(key, value)| (key.as_str(), value.as_str()))
            .collect();
        assert_eq!(env, vec![("KEEP", "3"), ("POOL_SIZE", "12")]);
    }

    #[test]
    fn each_kind_of_change_no_environment_can_hold_is_refused() {
        let long_key = "K".repeat(MAX_KEY_BYTES + 1);
        let big = "v".repeat(MAX_VALUE_BYTES + 1);
        let many: Vec<String> = (0..=MAX_KEYS).map(|index| format!("K{index}")).collect();
        let many: Vec<&str> = many.iter().map(String::as_str).collect();
        assert_eq!(change(&[], &[]).check(), Err(EnvChangeError::Empty));
        assert_eq!(change(&[], &many).check(), Err(EnvChangeError::TooManyKeys));
        assert!(matches!(
            change(&[("A=B", "1")], &[]).check(),
            Err(EnvChangeError::BadKey(_))
        ));
        assert!(matches!(
            change(&[], &[&long_key]).check(),
            Err(EnvChangeError::BadKey(_))
        ));
        assert_eq!(
            change(&[("A", "a\0b")], &[]).check(),
            Err(EnvChangeError::BadValue("A".to_string()))
        );
        assert_eq!(
            change(&[("A", &big)], &[]).check(),
            Err(EnvChangeError::BadValue("A".to_string()))
        );
        assert_eq!(
            change(&[("A", "1")], &["A"]).check(),
            Err(EnvChangeError::SetAndUnset("A".to_string()))
        );
    }

    #[test]
    fn no_refusal_names_a_value() {
        let error = change(&[("DB_PASSWORD", "hunter2\0")], &[])
            .check()
            .unwrap_err();
        assert!(!error.to_string().contains("hunter2"), "{error}");
    }
}
