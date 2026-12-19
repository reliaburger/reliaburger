//! The lines of a Rust file that ship: everything but its `#[cfg(test)]`
//! items.
//!
//! `relish agent explain` and `why` search the source for where a finding
//! or rule is decided and where a threshold is defined, and a match inside
//! a test would be a false answer. A test-only item can sit anywhere: a
//! counter or a fault hook between production items, a field, a statement,
//! a match arm. So this reads the file as Rust tokens, finds each
//! `#[cfg(test)]` attribute, and blanks the item it applies to, rather than
//! stopping at the first one (#3024).
//!
//! It is a token scanner, not a parser: `syn` is only a dev-dependency, and
//! it would grow `relish` for one search. Strings, chars and comments are
//! skipped whole, so a brace inside one doesn't count.

/// Each line of `text`, with the lines of its test-only items blank, so a
/// line's index is still its line number less one.
///
/// A line is blanked only when nothing but the test-only item (and a
/// trailing `//` comment) is on it, so `fn f(a: u8, #[cfg(test)] b: u8)` on
/// one line is kept whole.
pub fn production_lines(text: &str) -> Vec<&str> {
    let mut lines: Vec<&str> = text.lines().collect();
    if !text.contains("test") {
        return lines;
    }
    let starts: Vec<usize> = text
        .split_inclusive('\n')
        .scan(0, |offset, line| {
            let start = *offset;
            *offset += line.len();
            Some(start)
        })
        .collect();
    let line_of = |offset: usize| starts.partition_point(|&start| start <= offset) - 1;
    for (start, end) in test_spans(text) {
        let (first, last) = (line_of(start), line_of(end - 1));
        for index in first..=last {
            let line_start = starts[index];
            let line_end = line_start + lines[index].len();
            let clear_before = index > first || text[line_start..start].trim().is_empty();
            let after = if index == last {
                text[end.min(line_end)..line_end].trim()
            } else {
                ""
            };
            if clear_before && (after.is_empty() || after.starts_with("//")) {
                lines[index] = "";
            }
        }
    }
    lines
}

/// One token the scan cares about. Whitespace and comments aren't tokens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Token {
    /// `(`, `[` or `{`.
    Open(u8),
    /// `)`, `]` or `}`.
    Close(u8),
    /// Any other single punctuation byte.
    Punct(u8),
    /// An identifier or keyword.
    Word,
    /// A string, char, number or lifetime: skipped whole.
    Literal,
}

/// A token and the bytes of `text` it covers.
#[derive(Debug, Clone, Copy)]
struct Spanned {
    token: Token,
    start: usize,
    end: usize,
}

/// The byte ranges of `text`'s test-only items, each from its
/// `#[cfg(test)]` to the item's last token.
fn test_spans(text: &str) -> Vec<(usize, usize)> {
    let tokens = tokenise(text);
    let mut spans = Vec::new();
    let mut index = 0;
    while index < tokens.len() {
        let Some((inner, after)) = test_attribute(text, &tokens, index) else {
            index += 1;
            continue;
        };
        let end = if inner {
            enclosing_end(&tokens, after)
        } else {
            item_end(text, &tokens, after)
        };
        let last = end.max(after) - 1;
        spans.push((tokens[index].start, tokens[last].end));
        index = end.max(after);
    }
    spans
}

/// When the tokens from `index` are a `#[cfg(test)]` (or `#![cfg(test)]`,
/// or `cfg(all(test, ...))`), whether it's an inner attribute and the
/// index of the token after its `]`.
fn test_attribute(text: &str, tokens: &[Spanned], index: usize) -> Option<(bool, usize)> {
    if tokens[index].token != Token::Punct(b'#') {
        return None;
    }
    let inner = tokens.get(index + 1)?.token == Token::Punct(b'!');
    let open = index + 1 + usize::from(inner);
    if tokens.get(open)?.token != Token::Open(b'[') {
        return None;
    }
    let close = matching(tokens, open);
    let body: String = tokens[open + 1..close.min(tokens.len())]
        .iter()
        .map(|token| &text[token.start..token.end])
        .collect();
    let test_only = body == "cfg(test)" || body.starts_with("cfg(all(test,");
    test_only.then_some((inner, (close + 1).min(tokens.len())))
}

/// The index one past the last token of the item that starts at `from`.
fn item_end(text: &str, tokens: &[Spanned], from: usize) -> usize {
    let word = |index: usize| {
        tokens
            .get(index)
            .filter(|token| token.token == Token::Word)
            .map(|token| &text[token.start..token.end])
    };
    let mut index = from;
    // Its other attributes, its visibility and its qualifiers.
    loop {
        match (tokens.get(index).map(|token| token.token), word(index)) {
            (Some(Token::Punct(b'#')), _)
                if tokens.get(index + 1).map(|token| token.token) == Some(Token::Open(b'[')) =>
            {
                index = matching(tokens, index + 1) + 1;
            }
            (_, Some("pub")) => {
                index += 1;
                if tokens.get(index).map(|token| token.token) == Some(Token::Open(b'(')) {
                    index = matching(tokens, index) + 1;
                }
            }
            (_, Some("extern")) => {
                index += 1;
                if tokens.get(index).map(|token| token.token) == Some(Token::Literal) {
                    index += 1;
                }
            }
            (_, Some("unsafe" | "async" | "default")) => index += 1,
            _ => break,
        }
    }
    let shape = match word(index) {
        Some("const") if !matches!(word(index + 1), Some("fn" | "unsafe" | "async" | "extern")) => {
            Shape::Statement
        }
        Some("use" | "static" | "let" | "type" | "crate") => Shape::Statement,
        Some(
            "fn" | "const" | "mod" | "impl" | "struct" | "enum" | "trait" | "union" | "macro_rules",
        ) => Shape::Item,
        _ => Shape::Element,
    };
    shape_end(text, tokens, from, shape)
}

/// How an item ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Shape {
    /// `use`, `const`, `static`, `let`: at its `;`.
    Statement,
    /// `fn`, `mod`, `impl`, `struct` and the rest: after its `{ ... }`, or
    /// at its `;`.
    Item,
    /// A field, an argument, a match arm or an expression: at its `,` or
    /// `;`, after a block nothing continues, or before the bracket that
    /// closes the list it's in.
    Element,
}

/// The index one past the last token of an item of `shape` whose tokens
/// (after its attributes) start at `from`.
fn shape_end(text: &str, tokens: &[Spanned], from: usize, shape: Shape) -> usize {
    let mut angles = 0_i32;
    let mut index = from;
    while let Some(token) = tokens.get(index) {
        match token.token {
            Token::Close(_) => return index,
            Token::Punct(b';') => return index + 1,
            Token::Open(b'{') if shape != Shape::Statement => {
                let after = matching(tokens, index) + 1;
                if shape == Shape::Item || after >= tokens.len() {
                    return after.min(tokens.len());
                }
                let next = tokens[after];
                match next.token {
                    Token::Punct(b',' | b';') => return after + 1,
                    // A method on the block, `?`, or an `else`: it goes on.
                    Token::Punct(b'.' | b'?') => index = after,
                    Token::Word if &text[next.start..next.end] == "else" => index = after,
                    _ => return after,
                }
            }
            Token::Open(_) => index = matching(tokens, index) + 1,
            Token::Punct(b',') if shape == Shape::Element && angles <= 0 => return index + 1,
            Token::Punct(b'<') => {
                angles += 1;
                index += 1;
            }
            Token::Punct(b'>') => {
                // `->` and `=>` aren't closing angle brackets.
                let arrow = index > 0
                    && tokens[index - 1].end == token.start
                    && matches!(tokens[index - 1].token, Token::Punct(b'-' | b'='));
                if !arrow {
                    angles -= 1;
                }
                index += 1;
            }
            _ => index += 1,
        }
    }
    tokens.len()
}

/// The index of the bracket that closes the block `from` is in, or the end.
fn enclosing_end(tokens: &[Spanned], from: usize) -> usize {
    let mut index = from;
    while let Some(token) = tokens.get(index) {
        match token.token {
            Token::Close(_) => return index,
            Token::Open(_) => index = matching(tokens, index) + 1,
            _ => index += 1,
        }
    }
    tokens.len()
}

/// The index of the bracket that closes the one at `open`, or the number
/// of tokens when it's never closed.
fn matching(tokens: &[Spanned], open: usize) -> usize {
    let mut depth = 0_usize;
    for (index, token) in tokens.iter().enumerate().skip(open) {
        match token.token {
            Token::Open(_) => depth += 1,
            Token::Close(_) => {
                depth -= 1;
                if depth == 0 {
                    return index;
                }
            }
            _ => {}
        }
    }
    tokens.len()
}

/// `text` as tokens, without whitespace and comments.
fn tokenise(text: &str) -> Vec<Spanned> {
    let bytes = text.as_bytes();
    let mut tokens = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        let next = bytes.get(index + 1).copied();
        let (token, end) = match byte {
            _ if byte.is_ascii_whitespace() => {
                index += 1;
                continue;
            }
            b'/' if next == Some(b'/') => {
                index = bytes[index..]
                    .iter()
                    .position(|&byte| byte == b'\n')
                    .map_or(bytes.len(), |offset| index + offset);
                continue;
            }
            b'/' if next == Some(b'*') => {
                index = block_comment_end(bytes, index);
                continue;
            }
            b'"' => (Token::Literal, string_end(bytes, index + 1)),
            b'\'' => (Token::Literal, quote_end(text, index)),
            b'(' | b'[' | b'{' => (Token::Open(byte), index + 1),
            b')' | b']' | b'}' => (Token::Close(byte), index + 1),
            b'0'..=b'9' => (Token::Literal, word_end(bytes, index)),
            _ if byte == b'_' || byte.is_ascii_alphabetic() || !byte.is_ascii() => {
                let end = word_end(bytes, index);
                match (&text[index..end], bytes.get(end)) {
                    ("r" | "br" | "cr", Some(b'"' | b'#')) => match raw_string_end(bytes, end) {
                        Some(end) => (Token::Literal, end),
                        // `r#type`: a raw identifier.
                        None => (Token::Word, end),
                    },
                    ("b" | "c", Some(b'"')) => (Token::Literal, string_end(bytes, end + 1)),
                    ("b", Some(b'\'')) => (Token::Literal, quote_end(text, end)),
                    _ => (Token::Word, end),
                }
            }
            _ => (Token::Punct(byte), index + 1),
        };
        tokens.push(Spanned {
            token,
            start: index,
            end,
        });
        index = end;
    }
    tokens
}

/// The end of the identifier, keyword or number at `start`.
fn word_end(bytes: &[u8], start: usize) -> usize {
    bytes[start..]
        .iter()
        .position(|&byte| !(byte == b'_' || byte.is_ascii_alphanumeric() || !byte.is_ascii()))
        .map_or(bytes.len(), |offset| start + offset)
}

/// The end of the `/* ... */` comment at `start`. They nest.
fn block_comment_end(bytes: &[u8], start: usize) -> usize {
    let mut depth = 0_usize;
    let mut index = start;
    while index + 1 < bytes.len() {
        match (bytes[index], bytes[index + 1]) {
            (b'/', b'*') => {
                depth += 1;
                index += 2;
            }
            (b'*', b'/') => {
                depth -= 1;
                index += 2;
                if depth == 0 {
                    return index;
                }
            }
            _ => index += 1,
        }
    }
    bytes.len()
}

/// The end of a string whose contents start at `from`, after its `"`.
fn string_end(bytes: &[u8], from: usize) -> usize {
    let mut index = from;
    while index < bytes.len() {
        match bytes[index] {
            b'\\' => index += 2,
            b'"' => return index + 1,
            _ => index += 1,
        }
    }
    bytes.len()
}

/// The end of a raw string whose `#`s or `"` start at `from`, or `None`
/// when what follows isn't one.
fn raw_string_end(bytes: &[u8], from: usize) -> Option<usize> {
    let hashes = bytes[from..]
        .iter()
        .take_while(|&&byte| byte == b'#')
        .count();
    if bytes.get(from + hashes) != Some(&b'"') {
        return None;
    }
    let mut index = from + hashes + 1;
    while index < bytes.len() {
        let closed = bytes[index] == b'"'
            && bytes[index + 1..]
                .iter()
                .take(hashes)
                .filter(|&&byte| byte == b'#')
                .count()
                == hashes;
        if closed {
            return Some(index + 1 + hashes);
        }
        index += 1;
    }
    Some(bytes.len())
}

/// The end of the char literal or lifetime whose `'` is at `start`.
fn quote_end(text: &str, start: usize) -> usize {
    let bytes = text.as_bytes();
    if bytes.get(start + 1) == Some(&b'\\') {
        // An escape: `'\n'`, `'\''`, `'\u{1F600}'`.
        let from = (start + 3).min(bytes.len());
        return bytes[from..]
            .iter()
            .position(|&byte| byte == b'\'')
            .map_or(bytes.len(), |offset| from + offset + 1);
    }
    let Some(character) = text[start + 1..].chars().next() else {
        return bytes.len();
    };
    let after = start + 1 + character.len_utf8();
    if bytes.get(after) == Some(&b'\'') {
        after + 1
    } else {
        // A lifetime, `'a`: the identifier after the quote.
        word_end(bytes, start + 1).max(start + 1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The non-blank lines `production_lines` keeps, trimmed.
    fn kept(text: &str) -> Vec<&str> {
        production_lines(text)
            .into_iter()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .collect()
    }

    #[test]
    fn code_below_a_test_only_item_is_kept_and_the_test_module_is_not() {
        let text = "\
#[cfg(test)]
static CALLS: AtomicUsize = AtomicUsize::new(0);

pub const BELOW: u64 = 1;

#[cfg(test)]
mod tests {
    const IN_TESTS: u64 = 2;
}
";
        assert_eq!(kept(text), ["pub const BELOW: u64 = 1;"]);
    }

    #[test]
    fn every_line_keeps_its_number() {
        let text = "#[cfg(test)]\nuse std::fmt;\nconst A: u8 = 1;\n";
        let lines = production_lines(text);
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[2], "const A: u8 = 1;");
    }

    #[test]
    fn a_test_only_fn_ends_at_its_own_brace_whatever_its_strings_hold() {
        let text = r##"
#[cfg(test)]
fn hook(text: &str) -> bool {
    let open = "{ { {";
    let close = '}';
    let raw = r"}}";
    let fenced = r#"}"#;
    // a comment with a } in it
    /* and a block comment { /* nested } */ */
    text.contains(open) || text.contains(close)
}

pub fn after() {}
"##;
        assert_eq!(kept(text), ["pub fn after() {}"]);
    }

    #[test]
    fn a_test_only_use_ends_at_its_semicolon() {
        let text = "\
#[cfg(test)]
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
";
        assert_eq!(kept(text), ["use std::time::Duration;"]);
    }

    #[test]
    fn a_test_only_impl_struct_and_const_are_skipped() {
        let text = "\
#[cfg(test)]
pub(crate) const FAKE: Fake = Fake { a: 1, b: [2, 3] };
#[cfg(test)]
#[derive(Debug)]
struct Fake {
    a: u8,
}
#[cfg(test)]
impl Fake {
    fn new() -> Self {
        Fake { a: 0 }
    }
}
#[cfg(test)]
struct Unit;
#[cfg(test)]
const fn zero() -> u8 {
    0
}
const REAL: u8 = 1;
";
        assert_eq!(kept(text), ["const REAL: u8 = 1;"]);
    }

    #[test]
    fn a_test_only_field_or_statement_inside_production_code_is_skipped() {
        let text = "\
struct Store {
    #[cfg(test)]
    faults: HashMap<String, Fault>,
    data: Vec<u8>,
}

fn write(store: &Store) {
    #[cfg(test)]
    if store.faults.contains_key(\"write\") {
        return;
    }
    flush(store);
}

fn read(
    path: &Path,
    #[cfg(test)] fault: Option<&Fault>,
) -> u8 {
    0
}
";
        assert_eq!(
            kept(text),
            [
                "struct Store {",
                "data: Vec<u8>,",
                "}",
                "fn write(store: &Store) {",
                "flush(store);",
                "}",
                "fn read(",
                "path: &Path,",
                ") -> u8 {",
                "0",
                "}",
            ]
        );
    }

    #[test]
    fn a_test_only_match_arm_with_a_block_ends_at_its_brace() {
        let text = "\
match fault {
    #[cfg(test)]
    Fault::Slow => {
        sleep();
    }
    Fault::None => go(),
}
";
        assert_eq!(kept(text), ["match fault {", "Fault::None => go(),", "}"]);
    }

    #[test]
    fn an_attribute_that_only_mentions_test_is_production() {
        let text = "\
#[cfg(not(test))]
const A: u8 = 1;
#[cfg(any(test, feature = \"x\"))]
const B: u8 = 2;
#[cfg(all(test, target_os = \"linux\"))]
const C: u8 = 3;
";
        assert_eq!(
            kept(text),
            [
                "#[cfg(not(test))]",
                "const A: u8 = 1;",
                "#[cfg(any(test, feature = \"x\"))]",
                "const B: u8 = 2;",
            ]
        );
    }

    #[test]
    fn an_inner_cfg_test_hides_the_rest_of_its_module() {
        let text = "\
mod helpers {
    #![cfg(test)]
    pub fn helper() {}
}
const A: u8 = 1;
";
        assert_eq!(kept(text), ["mod helpers {", "}", "const A: u8 = 1;"]);
    }

    #[test]
    fn a_cfg_test_in_a_string_or_comment_is_not_an_attribute() {
        let text = "\
// #[cfg(test)]
const A: &str = \"#[cfg(test)]\";
const B: u8 = 1;
";
        assert_eq!(
            kept(text),
            [
                "// #[cfg(test)]",
                "const A: &str = \"#[cfg(test)]\";",
                "const B: u8 = 1;"
            ]
        );
    }

    #[test]
    fn a_lifetime_is_not_a_char() {
        let text = "\
#[cfg(test)]
fn first<'a>(items: &'a [u8]) -> &'a u8 {
    &items[0]
}
const A: u8 = 1;
";
        assert_eq!(kept(text), ["const A: u8 = 1;"]);
    }

    /// Over the real source: every line above a file's first `cfg(test)`
    /// is kept as it is, and every line of a top-level `#[cfg(test)] mod
    /// tests { ... }` is blank.
    #[test]
    fn the_real_source_keeps_its_production_code_and_loses_its_tests() {
        let bundle = super::super::Bundle::load().expect("the source bundle");
        let mut modules = 0;
        for (path, text) in bundle.texts() {
            if !path.starts_with("src/") || !path.ends_with(".rs") {
                continue;
            }
            let original: Vec<&str> = text.lines().collect();
            let lines = production_lines(text);
            assert_eq!(lines.len(), original.len(), "{path}");
            let above = original
                .iter()
                .take_while(|line| !line.contains("cfg(test") && !line.contains("cfg(all(test"));
            for (index, line) in above.enumerate() {
                assert_eq!(lines[index], *line, "{path}:{}", index + 1);
            }
            for start in 0..original.len().saturating_sub(1) {
                if original[start] != "#[cfg(test)]" || original[start + 1] != "mod tests {" {
                    continue;
                }
                let end = (start..original.len())
                    .find(|&index| original[index] == "}")
                    .unwrap_or(original.len() - 1);
                for (index, line) in lines.iter().enumerate().take(end + 1).skip(start) {
                    assert_eq!(*line, "", "{path}:{}", index + 1);
                }
                modules += 1;
            }
        }
        assert!(modules > 100, "only {modules} test modules");
    }

    #[test]
    fn an_unterminated_test_item_hides_the_rest_of_the_file() {
        let text = "const A: u8 = 1;\n#[cfg(test)]\nmod tests {\n    fn f() {}\n";
        assert_eq!(kept(text), ["const A: u8 = 1;"]);
    }
}
