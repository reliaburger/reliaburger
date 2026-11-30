//! Errors that print their cause once (#2577).
//!
//! An error can say what caused it in two ways: print it in its own
//! message (`"failed to parse TOML: {0}"`), or return it from
//! [`std::error::Error::source`] for whoever walks the chain. Doing both
//! makes anyhow's `{:#}` print the cause twice. Most of the crate's errors
//! print it, because Bun logs and the API send an error's plain `{}`, and
//! they must say why. So those keep the cause out of `source()`, and
//! thiserror's `#[from]`, which always makes its field the source, gives
//! way to [`cause_from!`]. `tests/suite/error_chains.rs` checks every
//! error in `src/` for the doubled shape.

use std::error::Error;

/// `error`'s message followed by every `source()` beneath it, joined with
/// `": "`, as anyhow's `{:#}` prints a chain. For a message that prints a
/// third-party error whose own message leaves its cause to `source()`:
/// aya's `MapError` says "`bpf_map_update_elem` failed" and returns the
/// errno.
pub fn joined(error: &dyn Error) -> String {
    let mut message = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        message.push_str(": ");
        message.push_str(&cause.to_string());
        source = cause.source();
    }
    message
}

/// `impl From<Cause> for Error` for each `Error::Variant(Cause)` listed:
/// the conversion `?` uses, which `#[from]` would give, without making the
/// cause the variant's `source()` as `#[from]` also does.
///
/// ```ignore
/// cause_from!(ConfigError::TomlParse(toml::de::Error));
/// ```
///
/// An attribute before an entry goes on its `impl`, for a variant that
/// only exists under a `cfg`.
macro_rules! cause_from {
    ($($(#[$attribute:meta])* $error:ident :: $variant:ident ( $cause:ty )),+ $(,)?) => {
        $(
            $(#[$attribute])*
            impl From<$cause> for $error {
                fn from(cause: $cause) -> Self {
                    $error::$variant(cause)
                }
            }
        )+
    };
}

pub(crate) use cause_from;

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, thiserror::Error)]
    enum Outer {
        #[error("loading failed: {0}")]
        Load(std::io::Error),
    }

    cause_from!(Outer::Load(std::io::Error));

    #[derive(Debug, thiserror::Error)]
    #[error("the call failed")]
    struct HidesItsCause {
        #[source]
        cause: std::io::Error,
    }

    fn load() -> Result<(), Outer> {
        Err(std::io::Error::other("disk on fire"))?;
        Ok(())
    }

    #[test]
    fn a_listed_cause_converts_with_question_mark_and_prints_once() {
        let error = load().unwrap_err();
        assert_eq!(error.to_string(), "loading failed: disk on fire");
        assert!(error.source().is_none());
        assert_eq!(
            format!("{:#}", anyhow::Error::from(error)),
            "loading failed: disk on fire"
        );
    }

    #[test]
    fn joined_prints_a_cause_the_message_leaves_to_source() {
        let error = HidesItsCause {
            cause: std::io::Error::other("permission denied"),
        };
        assert_eq!(joined(&error), "the call failed: permission denied");
    }
}
