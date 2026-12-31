//! No issue numbers in the text Reliaburger shows (#3362), checked
//! mechanically.
//!
//! An operator reading "…once a leader grants the lease (#3352)" in the
//! journal learns nothing from the number, and it reads like a leftover. The
//! issue belongs in the code comment beside the line, where the next
//! developer looks for it.
//!
//! The rule parses every file in `src/` with `syn` and fails on any string
//! literal whose text holds `(#` and a digit, such as `(#3352)` or
//! `(#631, #632)`. It reads every string literal outside test code, inside
//! macro calls (`diag!`, `format!`, `eprintln!`, `bail!`) as well as in
//! ordinary expressions, so Bun's journal lines, `relish` output, `wtf`
//! findings and API error text are all covered. It leaves out:
//!
//! - comments and doc comments, which only developers read;
//! - test code: anything under a `cfg` naming `test`, and `#[test]`
//!   functions. A test's own failure message may cite the issue it guards;
//! - `src/testkit/` and `src/fuzz/`, the test harness and the fuzz targets,
//!   which no operator runs.
//!
//! A bare `#3352` without the parenthesis isn't flagged: prose such as
//! "step #2" uses that shape, and every reference the issue found was in
//! parentheses.

use std::path::{Path, PathBuf};

use proc_macro2::{TokenStream, TokenTree};
use syn::visit::Visit;

use crate::blocking_rule::is_cfg_test;

/// A string literal that cites an issue.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Citation {
    line: usize,
    text: String,
}

#[derive(Default)]
struct LiteralVisitor {
    citations: Vec<Citation>,
    /// Out-of-line modules declared test-only (`#[cfg(test)] mod tests;`),
    /// whose files the rule skips.
    test_modules: Vec<String>,
}

impl LiteralVisitor {
    fn check(&mut self, span: proc_macro2::Span, text: String) {
        if cites_an_issue(&text) {
            self.citations.push(Citation {
                line: span.start().line,
                text,
            });
        }
    }

    fn check_tokens(&mut self, tokens: TokenStream) {
        let mut after_hash = false;
        for token in tokens {
            match token {
                TokenTree::Literal(literal) => {
                    if let syn::Lit::Str(string) = syn::Lit::new(literal) {
                        self.check(string.span(), string.value());
                    }
                }
                // `#[...]` inside a macro body is an attribute, such as a
                // doc comment on a `thread_local!` static.
                TokenTree::Group(group) if !after_hash => self.check_tokens(group.stream()),
                TokenTree::Group(_) | TokenTree::Ident(_) => {}
                TokenTree::Punct(ref punct) => {
                    after_hash = punct.as_char() == '#';
                    continue;
                }
            }
            after_hash = false;
        }
    }
}

impl<'ast> Visit<'ast> for LiteralVisitor {
    // Doc comments are `#[doc = "..."]` attributes; `cfg` and the like hold
    // no user text either.
    fn visit_attribute(&mut self, _attribute: &'ast syn::Attribute) {}

    fn visit_lit_str(&mut self, string: &'ast syn::LitStr) {
        self.check(string.span(), string.value());
    }

    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        self.check_tokens(mac.tokens.clone());
    }

    fn visit_item_mod(&mut self, item: &'ast syn::ItemMod) {
        if !is_cfg_test(&item.attrs) {
            syn::visit::visit_item_mod(self, item);
        } else if item.content.is_none() {
            self.test_modules.push(item.ident.to_string());
        }
    }

    fn visit_item_macro(&mut self, item: &'ast syn::ItemMacro) {
        if !is_cfg_test(&item.attrs) {
            syn::visit::visit_item_macro(self, item);
        }
    }

    fn visit_item_fn(&mut self, item: &'ast syn::ItemFn) {
        if !is_cfg_test(&item.attrs) {
            syn::visit::visit_item_fn(self, item);
        }
    }

    fn visit_item_impl(&mut self, item: &'ast syn::ItemImpl) {
        if !is_cfg_test(&item.attrs) {
            syn::visit::visit_item_impl(self, item);
        }
    }

    fn visit_impl_item_fn(&mut self, item: &'ast syn::ImplItemFn) {
        if !is_cfg_test(&item.attrs) {
            syn::visit::visit_impl_item_fn(self, item);
        }
    }

    fn visit_item_const(&mut self, item: &'ast syn::ItemConst) {
        if !is_cfg_test(&item.attrs) {
            syn::visit::visit_item_const(self, item);
        }
    }

    fn visit_item_static(&mut self, item: &'ast syn::ItemStatic) {
        if !is_cfg_test(&item.attrs) {
            syn::visit::visit_item_static(self, item);
        }
    }

    fn visit_stmt(&mut self, stmt: &'ast syn::Stmt) {
        let test_only = match stmt {
            syn::Stmt::Local(local) => is_cfg_test(&local.attrs),
            syn::Stmt::Macro(mac) => is_cfg_test(&mac.attrs),
            _ => false,
        };
        if !test_only {
            syn::visit::visit_stmt(self, stmt);
        }
    }
}

/// Whether `text` holds an issue reference: `(#` followed by a digit.
fn cites_an_issue(text: &str) -> bool {
    text.match_indices("(#").any(|(at, _)| {
        text[at + 2..]
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_digit())
    })
}

/// The string literals in one file's source that cite an issue.
fn citations(source: &str) -> Vec<Citation> {
    scan(source).citations
}

fn scan(source: &str) -> LiteralVisitor {
    let file = syn::parse_file(source).unwrap_or_else(|error| panic!("unparsable: {error}"));
    let mut visitor = LiteralVisitor::default();
    visitor.visit_file(&file);
    visitor.citations.sort();
    visitor
}

/// The files that hold `path`'s test-only child modules, by Rust's rules:
/// `a/b.rs` keeps child `x` in `a/b/x.rs` or `a/b/x/mod.rs`; `mod.rs` and
/// `lib.rs` keep theirs beside them.
fn test_module_files(path: &Path, source: &str) -> Vec<PathBuf> {
    let Some(parent) = path.parent() else {
        return Vec::new();
    };
    let stem = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("");
    let directory = if matches!(stem, "mod" | "lib" | "main") {
        parent.to_path_buf()
    } else {
        parent.join(stem)
    };
    scan(source)
        .test_modules
        .iter()
        .flat_map(|name| {
            [
                directory.join(format!("{name}.rs")),
                directory.join(name).join("mod.rs"),
            ]
        })
        .collect()
}

fn rust_sources(directory: &Path, sources: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(directory).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            rust_sources(&path, sources);
        } else if path.extension().is_some_and(|extension| extension == "rs") {
            sources.push(path);
        }
    }
}

#[test]
fn no_user_visible_string_in_src_cites_an_issue() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let skipped = [root.join("testkit"), root.join("fuzz")];
    let mut sources = Vec::new();
    rust_sources(&root, &mut sources);
    sources.sort();
    // Test-only module files, found from their parents' declarations.
    let mut test_files = Vec::new();
    for path in &sources {
        let source = std::fs::read_to_string(path).unwrap();
        if source.contains("mod ") && source.contains("cfg(") {
            test_files.extend(test_module_files(path, &source));
        }
    }
    let mut found = Vec::new();
    for path in sources {
        if skipped.iter().any(|skip| path.starts_with(skip)) || test_files.contains(&path) {
            continue;
        }
        let source = std::fs::read_to_string(&path).unwrap();
        // Every literal the parser flags holds "(#" in the source too, so a
        // file without it needn't be parsed (parsing all of src/ is slow,
        // see file_lock::source_rule).
        if !source.contains("(#") {
            continue;
        }
        for citation in citations(&source) {
            found.push(format!(
                "{}:{}: {:?}",
                path.strip_prefix(&root).unwrap().display(),
                citation.line,
                citation.text
            ));
        }
    }
    assert!(
        found.is_empty(),
        "operators and users read these strings: move the issue number into a \
         code comment beside the line (#3362):\n{}",
        found.join("\n")
    );
}

#[test]
fn a_diag_line_citing_an_issue_is_flagged() {
    let found = citations(
        "fn f() {
            crate::diag!(\"writer lease: {message} (#3352)\");
        }",
    );
    assert_eq!(
        found,
        vec![Citation {
            line: 2,
            text: "writer lease: {message} (#3352)".into()
        }]
    );
}

#[test]
fn error_text_and_constants_citing_an_issue_are_flagged() {
    let found = citations(
        "const NOTE: &str = \"not yet (#359)\";
        fn f() -> Result<(), String> {
            Err(\"GPU workloads aren't supported yet (#359, #360)\".to_string())
        }
        impl X { fn g(&self) { let _ = format!(\"{}: retry (#1)\", self.0); } }",
    );
    let lines: Vec<_> = found.iter().map(|citation| citation.line).collect();
    assert_eq!(lines, [1, 3, 5]);
}

#[test]
fn comments_docs_and_test_code_are_not_flagged() {
    let found = citations(
        "/// Waits for the lease (#3352).
        fn f() {
            // Logged once (#3352).
            crate::diag!(\"writer lease: waiting\");
        }
        #[cfg(test)]
        mod tests {
            #[test]
            fn t() { assert!(true, \"regressed (#3352)\"); }
        }
        #[tokio::test]
        async fn u() { panic!(\"regressed (#3352)\"); }",
    );
    assert!(found.is_empty(), "{found:?}");
}

#[test]
fn doc_comments_inside_a_macro_and_test_only_macro_items_are_not_flagged() {
    let found = citations(
        "thread_local! {
            /// Counted per thread (#1622).
            static A: u32 = 0;
        }
        #[cfg(test)]
        thread_local! { static B: &str = \"(#2955)\"; }",
    );
    assert!(found.is_empty(), "{found:?}");
}

#[test]
fn a_test_only_module_file_is_found_from_its_parent() {
    let source = "#[cfg(test)]\nmod tests;\nmod real;\n";
    assert_eq!(
        test_module_files(Path::new("src/cluster/resilience.rs"), source),
        [
            PathBuf::from("src/cluster/resilience/tests.rs"),
            PathBuf::from("src/cluster/resilience/tests/mod.rs"),
        ]
    );
    assert_eq!(
        test_module_files(Path::new("src/grill/mod.rs"), source),
        [
            PathBuf::from("src/grill/tests.rs"),
            PathBuf::from("src/grill/tests/mod.rs"),
        ]
    );
}

#[test]
fn a_hash_without_a_parenthesis_or_digit_is_not_a_citation() {
    assert!(!cites_an_issue("step #2 of 3"));
    assert!(!cites_an_issue("a colour (#fff)"));
    assert!(!cites_an_issue("ends with (#"));
    assert!(cites_an_issue("see (#12)"));
}
