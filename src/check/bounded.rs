//! Parts of a verdict that are cut to a size before they're stored.
//!
//! A verdict has to fit in the council's log whatever it found, because a
//! check can't stay unfinished. So the leader cuts each part when it makes it.
//! Reading one back never refuses it for its size.

use serde::{Deserialize, Serialize};

/// Most entries a [`Capped`] list names.
pub const MAX_LISTED: usize = 16;

/// Most bytes a [`ShortText`] keeps.
pub const MAX_TEXT_BYTES: usize = 512;

/// The first [`MAX_LISTED`] of a list, and how long it really was.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Capped<T> {
    /// The first of them.
    pub first: Vec<T>,
    /// How many there were.
    pub total: u64,
}

impl<T> Default for Capped<T> {
    fn default() -> Self {
        Self {
            first: Vec::new(),
            total: 0,
        }
    }
}

impl<T: Clone> Capped<T> {
    /// Keep the first of `all`.
    pub fn of(all: &[T]) -> Self {
        Self {
            first: all.iter().take(MAX_LISTED).cloned().collect(),
            total: all.len() as u64,
        }
    }
}

impl<T> Capped<T> {
    /// Whether there was nothing to list.
    pub fn is_empty(&self) -> bool {
        self.total == 0
    }
}

/// Text from elsewhere, such as a policy's message, cut to
/// [`MAX_TEXT_BYTES`] at a character boundary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ShortText(String);

impl ShortText {
    /// Keep the start of `text`. What's cut is marked with an ellipsis.
    pub fn new(text: &str) -> Self {
        const MARK: &str = "…";
        if text.len() <= MAX_TEXT_BYTES {
            return Self(text.to_string());
        }
        let end = text.floor_char_boundary(MAX_TEXT_BYTES - MARK.len());
        Self(format!("{}{MARK}", &text[..end]))
    }

    /// The text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_long_list_keeps_its_start_and_its_real_length() {
        let all: Vec<u32> = (0..17).collect();
        let capped = Capped::of(&all);
        assert_eq!(capped.first, all[..16]);
        assert_eq!(capped.total, 17);
    }

    #[test]
    fn long_text_is_cut_between_characters_and_says_so() {
        let exact = "x".repeat(MAX_TEXT_BYTES);
        assert_eq!(ShortText::new(&exact).as_str(), exact);
        let long = "é".repeat(MAX_TEXT_BYTES);
        let cut = ShortText::new(&long);
        assert!(cut.as_str().len() <= MAX_TEXT_BYTES);
        assert!(cut.as_str().ends_with("é…"));
    }
}
