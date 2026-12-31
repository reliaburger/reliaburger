//! No issue numbers in the text Reliaburger shows (#3362), checked
//! mechanically.
//!
//! An operator reading "…once a leader grants the lease (#3352)" in the
//! journal learns nothing from the number, and it reads like a leftover. The
//! issue belongs in the code comment beside the line, where the next
//! developer looks for it.
//!
//! The rule parses files in `src/` with `syn` and fails on any user-visible
//! string that cites an issue, as
//! [`cites_an_issue`](crate::relish::command_reference::cites_an_issue)
//! decides (the help-text tests use the same matcher): `(#3352)`, `, #3284`,
//! `#2240:`, but not `PKCS#8`, `(#0f0)` or "step #2". It reads:
//!
//! - every string literal outside test code, in ordinary expressions and in
//!   macro calls (`diag!`, `format!`, `eprintln!`, `bail!`), so Bun's
//!   journal lines, `relish` output, `wtf` findings and API error text are
//!   covered;
//! - `#[error("…")]` attributes, the `Display` text of `thiserror` errors;
//! - doc comments on types that derive `JsonSchema`, with their fields and
//!   variants: they become the descriptions in `relish agent schema`, which
//!   agents read.
//!
//! It leaves out other comments and doc comments, which only developers
//! read; test code (anything under a `cfg` naming `test`, `#[test]`
//! functions and out-of-line `#[cfg(test)] mod x;` files), whose failure
//! messages may cite what they guard; and `src/testkit/` and `src/fuzz/`.
//! Clap's doc comments become `--help`, which the binaries' own tests check
//! by rendering it.

use std::path::{Path, PathBuf};

use proc_macro2::{TokenStream, TokenTree};
use syn::visit::Visit;

use crate::blocking_rule::is_cfg_test;
use crate::relish::command_reference::cites_an_issue;

/// A user-visible string that cites an issue.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Citation {
    line: usize,
    text: String,
}

#[derive(Default)]
struct LiteralVisitor {
    citations: Vec<Citation>,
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

    /// The text of the doc comments in `attrs`, as an agent reads it.
    fn check_docs(&mut self, attrs: &[syn::Attribute]) {
        for attr in attrs.iter().filter(|attr| attr.path().is_ident("doc")) {
            if let syn::Meta::NameValue(syn::MetaNameValue {
                value:
                    syn::Expr::Lit(syn::ExprLit {
                        lit: syn::Lit::Str(text),
                        ..
                    }),
                ..
            }) = &attr.meta
            {
                self.check(text.span(), text.value());
            }
        }
    }

    fn check_fields(&mut self, fields: &syn::Fields) {
        for field in fields {
            self.check_docs(&field.attrs);
        }
    }
}

/// Whether `attrs` derive `JsonSchema`, so their doc comments become schema
/// descriptions.
fn derives_json_schema(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|attr| {
        attr.path().is_ident("derive")
            && attr
                .meta
                .require_list()
                .is_ok_and(|list| list.tokens.to_string().contains("JsonSchema"))
    })
}

impl<'ast> Visit<'ast> for LiteralVisitor {
    // Doc comments are `#[doc = "..."]` attributes, read only where they
    // become schema text. `#[error("...")]` is an error's message.
    fn visit_attribute(&mut self, attribute: &'ast syn::Attribute) {
        if attribute.path().is_ident("error")
            && let Ok(list) = attribute.meta.require_list()
        {
            self.check_tokens(list.tokens.clone());
        }
    }

    fn visit_lit_str(&mut self, string: &'ast syn::LitStr) {
        self.check(string.span(), string.value());
    }

    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        self.check_tokens(mac.tokens.clone());
    }

    fn visit_item_mod(&mut self, item: &'ast syn::ItemMod) {
        if !is_cfg_test(&item.attrs) {
            syn::visit::visit_item_mod(self, item);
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

    fn visit_item_struct(&mut self, item: &'ast syn::ItemStruct) {
        if is_cfg_test(&item.attrs) {
            return;
        }
        if derives_json_schema(&item.attrs) {
            self.check_docs(&item.attrs);
            self.check_fields(&item.fields);
        }
        syn::visit::visit_item_struct(self, item);
    }

    fn visit_item_enum(&mut self, item: &'ast syn::ItemEnum) {
        if is_cfg_test(&item.attrs) {
            return;
        }
        if derives_json_schema(&item.attrs) {
            self.check_docs(&item.attrs);
            for variant in &item.variants {
                self.check_docs(&variant.attrs);
                self.check_fields(&variant.fields);
            }
        }
        syn::visit::visit_item_enum(self, item);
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

/// The user-visible strings in one file's source that cite an issue.
fn citations(source: &str) -> Vec<Citation> {
    let file = syn::parse_file(source).unwrap_or_else(|error| panic!("unparsable: {error}"));
    let mut visitor = LiteralVisitor::default();
    visitor.visit_file(&file);
    visitor.citations.sort();
    visitor.citations
}

/// Whether `source` may hold a citation the parser would flag, read line by
/// line without parsing. Comment lines are skipped, except doc comments in
/// a file that derives `JsonSchema`. Parsing every file in `src/` takes far
/// longer (see `file_lock::source_rule`), and most files cite issues only
/// in comments.
fn may_cite_an_issue(source: &str) -> bool {
    let schema = source.contains("JsonSchema");
    source.lines().any(|line| {
        let line = line.trim_start();
        let comment = line.starts_with("//");
        let doc = line.starts_with("///") || line.starts_with("//!");
        (!comment || (schema && doc)) && cites_an_issue(line)
    })
}

/// The names of the out-of-line modules `source` declares test-only, as in
/// `#[cfg(test)]` followed by `mod tests;`. Read from the text, so the
/// parent needn't be parsed.
fn test_module_names(source: &str) -> Vec<String> {
    let lines: Vec<&str> = source.lines().map(str::trim).collect();
    let mut names = Vec::new();
    for (at, line) in lines.iter().enumerate() {
        let test_cfg = line.starts_with("#[cfg(")
            && line
                .split(|c: char| !c.is_alphanumeric() && c != '_')
                .any(|word| word == "test");
        if !test_cfg {
            continue;
        }
        let Some(declaration) = lines[at + 1..].iter().find(|line| !line.starts_with("#[")) else {
            continue;
        };
        let declaration = declaration
            .strip_prefix("pub(crate) ")
            .or_else(|| declaration.strip_prefix("pub(super) "))
            .or_else(|| declaration.strip_prefix("pub "))
            .unwrap_or(declaration);
        if let Some(name) = declaration
            .strip_prefix("mod ")
            .and_then(|rest| rest.strip_suffix(';'))
        {
            names.push(name.trim().to_string());
        }
    }
    names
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
    test_module_names(source)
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
    let mut paths = Vec::new();
    rust_sources(&root, &mut paths);
    paths.sort();
    let sources: Vec<(PathBuf, String)> = paths
        .into_iter()
        .map(|path| {
            let source = std::fs::read_to_string(&path).unwrap();
            (path, source)
        })
        .collect();
    let test_files: Vec<PathBuf> = sources
        .iter()
        .flat_map(|(path, source)| test_module_files(path, source))
        .collect();
    let mut found = Vec::new();
    for (path, source) in &sources {
        let skip = skipped.iter().any(|skip| path.starts_with(skip)) || test_files.contains(path);
        if skip || !may_cite_an_issue(source) {
            continue;
        }
        for citation in citations(source) {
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
        "operators, users and agents read these strings: move the issue number into a \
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
        impl X { fn g(&self) { let _ = format!(\"{}: retry (#12)\", self.0); } }
        fn h() { refuse(\"(a rootless node has no such fence, #3284)\"); }",
    );
    let lines: Vec<_> = found.iter().map(|citation| citation.line).collect();
    assert_eq!(lines, [1, 3, 5, 6]);
}

#[test]
fn an_error_attribute_citing_an_issue_is_flagged() {
    let found = citations(
        "#[derive(Debug, thiserror::Error)]
        enum E {
            #[error(\"no leader yet (#1069); retry\")]
            NoLeader,
            #[error(\"bad {0}\")]
            Bad(String),
        }",
    );
    let lines: Vec<_> = found.iter().map(|citation| citation.line).collect();
    assert_eq!(lines, [3]);
}

#[test]
fn schema_doc_comments_citing_an_issue_are_flagged_and_others_are_not() {
    let found = citations(
        "/// Not in any schema (#1).
        struct Plain { /// nor this (#22)
            a: u32 }
        /// What an agent reads (#2829).
        #[derive(Serialize, JsonSchema)]
        struct Answer {
            /// A field (#33).
            a: u32,
        }
        #[derive(JsonSchema)]
        enum Kind {
            /// A variant (#44).
            One,
        }",
    );
    let lines: Vec<_> = found.iter().map(|citation| citation.line).collect();
    assert_eq!(lines, [4, 7, 12]);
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
fn hex_colours_and_short_numbers_are_not_citations() {
    let found = citations(
        "const STYLE: &str = \"color: #0f0; background: #00ff00\";
        const STEP: &str = \"step #2 of 3, PKCS#8\";",
    );
    assert!(found.is_empty(), "{found:?}");
}

#[test]
fn a_test_only_module_file_is_found_from_its_parent() {
    let source = "#[cfg(test)]\nmod tests;\nmod real;\n#[cfg(all(test, unix))]\n\
                  #[path = \"x.rs\"]\npub(crate) mod scratch;\n";
    assert_eq!(test_module_names(source), ["tests", "scratch"]);
    assert_eq!(
        test_module_files(
            Path::new("src/cluster/resilience.rs"),
            "#[cfg(test)]\nmod tests;\n"
        ),
        [
            PathBuf::from("src/cluster/resilience/tests.rs"),
            PathBuf::from("src/cluster/resilience/tests/mod.rs"),
        ]
    );
    assert_eq!(
        test_module_files(Path::new("src/grill/mod.rs"), "#[cfg(test)]\nmod tests;\n"),
        [
            PathBuf::from("src/grill/tests.rs"),
            PathBuf::from("src/grill/tests/mod.rs"),
        ]
    );
}

#[test]
fn the_text_filter_keeps_every_file_the_parser_would_flag() {
    for source in [
        "fn f() { diag!(\"waits (#3352)\"); }",
        "#[derive(Debug, thiserror::Error)]\nenum E {\n    #[error(\"x, #1069\")]\n    A,\n}",
        "#[derive(JsonSchema)]\nstruct S {\n    /// a field (#33)\n    a: u32,\n}",
    ] {
        assert!(!citations(source).is_empty(), "{source}");
        assert!(may_cite_an_issue(source), "{source}");
    }
    assert!(!may_cite_an_issue(
        "// Logged once (#3352).\n/// Doc (#1).\nfn f() {}"
    ));
}
