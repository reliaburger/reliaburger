//! An error that wraps another must say its cause once (#2577).
//!
//! thiserror makes a field the error's `source()` when it carries
//! `#[from]` or `#[source]`, or is simply named `source`. If the message
//! also prints that field (`"failed to parse TOML: {0}"`, `"{path}:
//! {source}"`), then anything that walks the chain (anyhow's `{:#}`, its
//! `Caused by:` list) prints the same text twice, as `relish local status`
//! did: "No such file or directory (os error 2): No such file or directory
//! (os error 2)". So an error either prints its cause or returns it, never
//! both: `#[error(transparent)]` forwards both the message and the source,
//! a message that prints the cause keeps the field out of `source()`
//! (`crate::error_chain::cause_from!` writes the `From` that `#[from]`
//! would have), and a message that doesn't print it may return it.
//!
//! The scan parses every file with `syn`, so doc comments, other
//! attributes and a variant spread over many lines don't hide one.

use std::path::{Path, PathBuf};

use syn::visit::Visit;

fn rust_sources(directory: &Path, found: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(directory).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            rust_sources(&path, found);
        } else if path.extension().is_some_and(|extension| extension == "rs") {
            found.push(path);
        }
    }
}

/// What an `#[error(...)]` attribute prints: its format string, and the
/// tokens after it (`.0`, `.source` in `#[error("{}", f(.0))]`). `None`
/// without one, or for `#[error(transparent)]`.
fn message(attributes: &[syn::Attribute]) -> Option<(String, String)> {
    let attribute = attributes
        .iter()
        .find(|attribute| attribute.path().is_ident("error"))?;
    let syn::Meta::List(list) = &attribute.meta else {
        return None;
    };
    let mut tokens = list.tokens.clone().into_iter();
    let first = tokens.next()?;
    let literal = syn::parse2::<syn::LitStr>(first.into()).ok()?;
    let rest: String = tokens
        .map(|token| token.to_string())
        .collect::<String>()
        .replace(' ', "");
    Some((literal.value(), rest))
}

/// The fields thiserror returns from `source()`: `0` for a tuple field.
fn source_fields(fields: &syn::Fields) -> Vec<String> {
    fields
        .iter()
        .enumerate()
        .filter(|(_, field)| {
            field.attrs.iter().any(|attribute| {
                attribute.path().is_ident("from") || attribute.path().is_ident("source")
            }) || field.ident.as_ref().is_some_and(|name| name == "source")
        })
        .map(|(index, field)| {
            field
                .ident
                .as_ref()
                .map_or_else(|| index.to_string(), ToString::to_string)
        })
        .collect()
}

/// Whether the message prints `field`: `{field}`, `{field:?}`, or `.field`
/// among the arguments after the format string.
fn prints(message: &(String, String), field: &str) -> bool {
    let (format, arguments) = message;
    let in_format =
        format.contains(&format!("{{{field}}}")) || format.contains(&format!("{{{field}:"));
    let argument = format!(".{field}");
    let in_arguments = arguments.match_indices(&argument).any(|(at, _)| {
        !arguments[at + argument.len()..]
            .chars()
            .next()
            .is_some_and(|next| next.is_alphanumeric() || next == '_')
    });
    in_format || in_arguments
}

struct Scan<'a> {
    path: &'a str,
    found: Vec<String>,
}

impl Scan<'_> {
    fn check(&mut self, name: String, attributes: &[syn::Attribute], fields: &syn::Fields) {
        let Some(message) = message(attributes) else {
            return;
        };
        for field in source_fields(fields) {
            if prints(&message, &field) {
                self.found.push(format!(
                    "{}: {name} prints {field}, its source: {:?}",
                    self.path, message.0
                ));
            }
        }
    }
}

impl<'ast> Visit<'ast> for Scan<'_> {
    fn visit_item_enum(&mut self, item: &'ast syn::ItemEnum) {
        for variant in &item.variants {
            self.check(
                format!("{}::{}", item.ident, variant.ident),
                &variant.attrs,
                &variant.fields,
            );
        }
        syn::visit::visit_item_enum(self, item);
    }

    fn visit_item_struct(&mut self, item: &'ast syn::ItemStruct) {
        self.check(item.ident.to_string(), &item.attrs, &item.fields);
        syn::visit::visit_item_struct(self, item);
    }
}

fn offenders_in(path: &str, text: &str) -> Vec<String> {
    let file = syn::parse_file(text).unwrap_or_else(|error| panic!("{path}: {error}"));
    let mut scan = Scan {
        path,
        found: Vec::new(),
    };
    scan.visit_file(&file);
    scan.found
}

#[test]
fn no_error_prints_the_cause_it_also_returns_as_its_source() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut sources = Vec::new();
    rust_sources(&root.join("src"), &mut sources);
    sources.sort();
    let mut offenders = Vec::new();
    for path in sources {
        let text = std::fs::read_to_string(&path).unwrap();
        let shown = path.strip_prefix(root).unwrap().display().to_string();
        offenders.extend(offenders_in(&shown, &text));
    }
    assert!(
        offenders.is_empty(),
        "these print their cause and return it from source(), so {{:#}} prints it twice; \
         use #[error(transparent)], or keep the message and drop #[from]/#[source] \
         (crate::error_chain::cause_from! writes the From), or rename a `source` field:\n{}",
        offenders.join("\n")
    );
}

/// The scan's own shapes: each way thiserror makes a field the source,
/// each way a message prints one, and what doesn't count.
#[test]
fn the_scan_sees_every_shape_of_a_cause_printed_twice() {
    let source = r#"
        enum Error {
            #[error("{0}")]
            Bare(#[from] io::Error),
            #[error("failed to parse TOML: {0}")]
            Prefixed(#[from] toml::de::Error),
            /// A doc comment between the message and the variant.
            #[error("read {path}: {source}")]
            #[allow(dead_code)]
            Implicit {
                path: PathBuf,
                source: io::Error,
            },
            #[error("write {path:?}: {cause:?}")]
            Attributed { path: PathBuf, #[source] cause: io::Error },
            #[error("map failed: {}", render(.0))]
            Argument(#[source] MapError),
            #[error(transparent)]
            Forwarded(#[from] io::Error),
            #[error("could not read the file")]
            SourceOnly(#[source] io::Error),
            #[error("not valid TOML: {0}")]
            Printed(toml::de::Error),
            #[error("read {path}: {cause}")]
            Renamed { path: PathBuf, cause: io::Error },
            #[error("{0} and {source_text}")]
            Similar(String, String),
        }
        #[error("{call} failed: {source}")]
        struct Syscall { call: &'static str, source: io::Error }
    "#;
    let found: Vec<String> = offenders_in("x.rs", source)
        .into_iter()
        .map(|line| line.split(" prints").next().unwrap().to_string())
        .collect();
    assert_eq!(
        found,
        [
            "x.rs: Error::Bare",
            "x.rs: Error::Prefixed",
            "x.rs: Error::Implicit",
            "x.rs: Error::Attributed",
            "x.rs: Error::Argument",
            "x.rs: Syscall",
        ]
    );
}
