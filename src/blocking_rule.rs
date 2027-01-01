//! No blocking file call runs directly in async code (#1857), checked
//! mechanically.
//!
//! A blocking file call made directly in async code ties up a runtime
//! worker until the kernel answers, and under writeback that can take
//! seconds. Whatever task is queued on that worker waits too. In the 0.2.8
//! gate it was the agent loop: a log forwarder's `SEEK_DATA` lseek held the
//! worker, and the loop's turn deadline couldn't fire because the loop's
//! task couldn't run (#1857). So the rule covers every async body in the
//! crate, not only the loop's.
//!
//! The check parses `src/` with `syn` and walks each `async fn`, `async`
//! block and `async` closure. A call there is blocking if it isn't awaited
//! and it is one of:
//!
//! - a `std::fs` or `fs::` function, or `File::open` / `File::create`;
//! - `OpenOptions::new()..open(..)`;
//! - `.sync_all()`, `.sync_data()` or `.set_len(..)`;
//! - a raw `nix` file call (`lseek`, `fallocate`, `fsync`, `fdatasync`,
//!   `ftruncate`);
//! - `std::thread::sleep`, which blocks its thread for the whole sleep;
//! - a read on a handle the async code holds (#2565): `.read(buf)`,
//!   `.read_to_end`, `.read_exact`, `.read_line` and the like, or
//!   `std::io::copy`, in a file that imports `std::io::Read`, `BufRead` or
//!   `FileExt` (with only tokio's traits in scope, a read is a future that
//!   something else awaits). A synchronous helper that reads this way isn't
//!   followed: decoders read in-memory buffers the same way;
//! - opening a `tokio::fs::File` (`File::open`, `File::create`,
//!   `OpenOptions::open`, `File::from_std`), awaited or not (#2565). Its
//!   reads and writes go to the blocking pool, but its close runs wherever
//!   it's dropped, and the last close of an unlinked file waits on the
//!   filesystem journal. Async code opens through
//!   `crate::off_runtime_drop`, whose files close on the blocking pool;
//! - making a tokio `UnixListener` (`bind`, `from_std`) in async code
//!   (#2924), which keeps its path's inode alive, so closing it once the
//!   path is unlinked frees the inode the same way; and std's
//!   `UnixListener::bind`, which creates the inode on the worker. Async
//!   code binds through `crate::off_runtime_drop::bind_unix_listener`;
//! - owning a `std::fs::File` in async code, which closes it where it's
//!   dropped (#2565), wherever the type says so: a by-value parameter of
//!   an async function, a trait's default `async fn` or an `async`
//!   closure, or a typed `let` whose type is or holds one
//!   (`BufReader<File>`, `Option<File>`), and a closure handed off the
//!   runtime that returns one, by its declared return type or because its
//!   last expression opens it. A borrow drops nothing, a `DropOffRuntime`
//!   closes on the blocking pool, and so does a parameter the body moves
//!   into a closure it hands off the runtime (`spawn_blocking(move ||
//!   drop(file))`);
//! - in Bun's code (every file but `relish`'s own), `eprintln!`,
//!   `eprint!`, `println!` and `print!`, which write to a stream on the
//!   calling thread and wait when it's slow (#2592). Bun prints through
//!   `crate::diag!` and `crate::diag_stdout!`, whose writer thread waits
//!   instead;
//! - a call of a synchronous crate function that is blocking (#1860): one
//!   whose own code makes one of the calls above, or calls another such
//!   function, however deep. The rule reads every file once to collect
//!   what each synchronous function calls, then marks functions blocking
//!   until a round adds none (a fixed point), then reads every file again
//!   for the calls. It resolves free functions and `Self::` and `Type::`
//!   calls, so a method called on a value (`store.load()`) needs listing
//!   in [`BLOCKING_HELPERS`].
//!
//! It reads macro arguments too (#1860): a `select!` arm's future,
//! precondition and body, a `join!`'s futures, and any other macro's
//! comma-separated arguments (`format!`, `assert!`), through
//! `crate::macro_args`, which the agent loop's await rule shares.
//!
//! "Isn't awaited" is what tells `std::fs` from `tokio::fs`: the tokio calls
//! are futures, so a call followed by `.await` is never blocking.
//!
//! Names are resolved through the file's `use` items first, renames
//! included, so `use std::fs as disk; disk::read(..)` is caught and
//! `use tokio::fs::File; File::open(..)` isn't. A name no `use` explains
//! (one from a glob import) is judged by its shape: `fs::read`,
//! `File::open`. For crate functions, a name no `use` explains is taken to
//! be the current module's own item or child module's.
//!
//! A call passes inside a closure handed to something that runs it off the
//! runtime, named by its resolved path ([`OFF_RUNTIME_FUNCTIONS`]): tokio's
//! `spawn_blocking` and `block_in_place`, std's thread `spawn`, and the
//! crate's own wrappers around `spawn_blocking`. `std::thread::scope` is
//! the opposite: its closure runs on the calling thread, which it blocks
//! until every thread spawned in it has finished, so the call itself counts
//! as blocking. A method passes on
//! its name only where the name can't mean anything else
//! ([`OFF_RUNTIME_METHODS`]), or on `self` in the one type that defines it
//! ([`OFF_RUNTIME_SELF_METHODS`]). A call also passes when its statement (or
//! the comment block above it) says `// BLOCKING-OK: <why>`.
//!
//! What it doesn't see: a method called on a value, unless its name is in
//! [`BLOCKING_HELPERS`]; a crate function reached through a glob import or
//! a `pub use` re-export; blocking calls in a `Drop` impl, which run where
//! the value is dropped, and so a value that holds a `std::fs::File` with
//! no type written where async code gets it (an `Arc<TaskResultIndex>`
//! from a map, an untyped `spawn_blocking` result that isn't an open):
//! knowing what a dropped value holds needs types, and `syn` has none
//! (#2565 wraps the ones it found in `DropOffRuntime` by hand); a macro
//! whose arguments aren't expressions
//! (`vec![x; n]`, `json!({..})`); and `#[cfg(test)]` code. The sites that
//! were already there when the rule arrived, and the `relish` CLI's that
//! the fixed point found, are in `blocking_rule_baseline.json`. That list
//! may only shrink. The CLI's own two shared helpers,
//! `BunClient::default_local` and `BuildInfo::current`, are tagged instead
//! (a one-shot read before any long-lived work), so a new command doesn't
//! inherit their sites; `relish mcp`, which is long-lived, calls the first
//! off the runtime.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use syn::spanned::Spanned;
use syn::visit::Visit;

use crate::macro_args::{MacroArgs, macro_args};

/// The comment that allows a blocking call in async code.
const TAG: &str = "BLOCKING-OK:";

/// Crate functions that do blocking file I/O themselves, matched by name,
/// called as a function or as a method. The fixed point finds free
/// functions and `Type::` calls on its own (#1860); this list is for a
/// method called on a value, whose type the rule can't know, and for a
/// name behind a glob import.
const BLOCKING_HELPERS: &[&str] = &[
    "data_start",
    "read_retained",
    "reclaim_ingested",
    "atomic_write",
    "write_checkpoint",
    // The upgrade manager's synchronous reads of its marker and history
    // (#2915); async code calls `status`, `reverted_upgrade_ids` and
    // `upgrade_in_flight_off_runtime`, which read on the blocking pool.
    "status_blocking",
    "upgrade_in_flight",
];

/// Reads on a handle the async code already holds (#2565). Only in async
/// code itself: a synchronous helper that reads this way isn't followed,
/// because the same methods read in-memory buffers in every decoder, and a
/// helper that opens its own file is already caught by the open.
const HANDLE_READ_METHODS: &[&str] = &[
    "read_to_end",
    "read_to_string",
    "read_exact",
    "read_line",
    "read_until",
    "read_at",
    "read_exact_at",
];

/// The traits that give a handle those methods synchronously. A file that
/// imports none of them can only be calling tokio's `AsyncReadExt` futures,
/// which may be awaited somewhere else (`select!`, `timeout`), so the rule
/// only looks for handle reads where one of these is in scope.
const SYNC_READ_TRAITS: &[&str] = &[
    "std::io::Read",
    "std::io::BufRead",
    "std::os::unix::fs::FileExt",
];

/// `std::io` functions that read a handle to its end, called in async code.
const HANDLE_READ_FUNCTIONS: &[&str] = &["std::io::copy", "std::io::read_to_string"];

/// The standard macros that write to stderr or stdout on the calling
/// thread (#2592). Bun's code uses `crate::diag!` and `crate::diag_stdout!`,
/// which hand the line to a writer thread.
const PRINT_MACROS: &[&str] = &["eprintln", "eprint", "println", "print"];

/// The files whose printing goes through `crate::diag`: everything Bun
/// runs. `relish`'s own code prints to the terminal it was started from,
/// and its output stays as it is.
fn runs_in_bun(path: &str) -> bool {
    !path.starts_with("src/relish/")
        && !matches!(
            path,
            "src/bin/relish.rs" | "src/bin/testapp.rs" | "src/diag.rs"
        )
}

/// The ways async code gets a `tokio::fs::File`. Its reads and writes run
/// on the blocking pool, but its close doesn't: dropped while idle, it
/// closes the file on whatever thread drops it (#2565).
const ASYNC_FILE_OPENERS: &[&str] = &[
    "tokio::fs::File::open",
    "tokio::fs::File::create",
    "tokio::fs::File::from_std",
];

/// Calls in async code whose value closes where it's dropped, on the
/// worker: a `tokio::fs::File` made from a std one, and a tokio Unix
/// socket listener, which keeps its path's inode alive, so its close frees
/// an unlinked one and waits on the journal (#2565, #2924).
const CLOSED_WHERE_DROPPED_CALLS: &[&str] = &[
    "tokio::fs::File::from_std",
    "tokio::net::UnixListener::bind",
    "tokio::net::UnixListener::from_std",
];

/// What a hit on a file opened in async code says after the call.
const CLOSED_WHERE_DROPPED: &str = " (closed where it's dropped)";

/// What a hit on a `std::fs::File` that async code owns says (#2565).
const STD_FILE_DROPPED: &str = "std::fs::File (closed where it's dropped)";

/// Methods whose value is still the file they're called on, its error
/// mapped: `File::open(path).map_err(..)?` opens a file all the same.
const PASS_THROUGH_METHODS: &[&str] = &["map_err", "context", "with_context"];

/// Raw `nix` file calls.
const NIX_FILE_CALLS: &[&str] = &["lseek", "fallocate", "fsync", "fdatasync", "ftruncate"];

/// Blocking methods on a `std::fs::File`.
const BLOCKING_METHODS: &[&str] = &["sync_all", "sync_data", "set_len"];

/// Functions whose closure argument runs off the async runtime, by their
/// resolved paths: tokio's and std's, and the crate's own wrappers around
/// `spawn_blocking`.
const OFF_RUNTIME_FUNCTIONS: &[&str] = &[
    "tokio::task::spawn_blocking",
    "tokio::task::block_in_place",
    "std::thread::spawn",
    "crate::bun::reusable_executor::pool::blocking",
    "crate::council::durable_log::run_blocking",
];

/// Methods whose closure argument runs off the runtime on whatever
/// receiver: no type here gives these names to anything else. The crate's
/// `SyncClaim::spawn_blocking` is one, called on a claim, not on `self`.
const OFF_RUNTIME_METHODS: &[&str] = &["spawn_blocking", "block_in_place"];

/// Methods that run their closure off the runtime only as the named type's
/// own private wrapper, called on `self`: `(type, method)`.
const OFF_RUNTIME_SELF_METHODS: &[(&str, &str)] = &[("ProcessControl", "run")];

/// Path roots a `use` doesn't need to explain.
const KNOWN_ROOTS: &[&str] = &["std", "core", "alloc", "crate", "tokio", "nix"];

/// Where the sites the rule found when it arrived are listed.
const BASELINE: &str = "src/blocking_rule_baseline.json";

/// One blocking call in async code: the file, the function it's in, and
/// what it calls. Line numbers move with every edit, so they aren't part
/// of the key.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Site {
    path: String,
    function: String,
    call: String,
}

impl std::fmt::Display for Site {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} in {}: {}", self.path, self.function, self.call)
    }
}

/// Whether `attrs` make an item test-only: a `cfg` that names `test`
/// (`#[cfg(test)]`, `#[cfg(all(test, target_os = "linux"))]`), or a test
/// function's own attribute (`#[test]`, `#[tokio::test]`).
pub(crate) fn is_cfg_test(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|attr| {
        let names_test = attr.path().is_ident("cfg")
            && attr.meta.require_list().is_ok_and(|list| {
                list.tokens
                    .to_string()
                    .split(|c: char| !c.is_alphanumeric() && c != '_')
                    .any(|word| word == "test")
            });
        names_test
            || attr
                .path()
                .segments
                .last()
                .is_some_and(|segment| segment.ident == "test")
    })
}

pub(crate) fn path_text(path: &syn::Path) -> String {
    path.segments
        .iter()
        .map(|segment| segment.ident.to_string())
        .collect::<Vec<_>>()
        .join("::")
}

/// The module a source file is, as a path from the crate root:
/// `src/grill/capture.rs` is `crate::grill::capture`.
fn module_of(path: &str) -> Vec<String> {
    let relative = path.strip_prefix("src/").unwrap_or(path);
    let relative = relative.strip_suffix(".rs").unwrap_or(relative);
    let mut module = vec!["crate".to_string()];
    module.extend(
        relative
            .split('/')
            .filter(|part| !matches!(*part, "lib" | "mod" | "main"))
            .map(str::to_string),
    );
    module
}

/// The names a file's non-test `use` items bring into scope, each with the
/// path it stands for. `use std::fs::{self as disk, File};` gives
/// `disk -> std::fs` and `File -> std::fs::File`. Globs bring no names.
fn use_aliases(file: &syn::File) -> std::collections::HashMap<String, Vec<String>> {
    fn walk(
        tree: &syn::UseTree,
        prefix: &mut Vec<String>,
        aliases: &mut std::collections::HashMap<String, Vec<String>>,
    ) {
        match tree {
            syn::UseTree::Path(path) => {
                prefix.push(path.ident.to_string());
                walk(&path.tree, prefix, aliases);
                prefix.pop();
            }
            syn::UseTree::Name(name) if name.ident == "self" => {
                if let Some(last) = prefix.last() {
                    aliases.insert(last.clone(), prefix.clone());
                }
            }
            syn::UseTree::Name(name) => {
                let mut full = prefix.clone();
                full.push(name.ident.to_string());
                aliases.insert(name.ident.to_string(), full);
            }
            syn::UseTree::Rename(rename) => {
                let mut full = prefix.clone();
                if rename.ident != "self" {
                    full.push(rename.ident.to_string());
                }
                aliases.insert(rename.rename.to_string(), full);
            }
            syn::UseTree::Glob(_) => {}
            syn::UseTree::Group(group) => {
                for item in &group.items {
                    walk(item, prefix, aliases);
                }
            }
        }
    }
    struct Uses(std::collections::HashMap<String, Vec<String>>);
    impl<'ast> Visit<'ast> for Uses {
        fn visit_item_use(&mut self, item: &'ast syn::ItemUse) {
            if !is_cfg_test(&item.attrs) {
                walk(&item.tree, &mut Vec::new(), &mut self.0);
            }
        }
        fn visit_item_mod(&mut self, item: &'ast syn::ItemMod) {
            if !is_cfg_test(&item.attrs) {
                syn::visit::visit_item_mod(self, item);
            }
        }
        fn visit_item_fn(&mut self, item: &'ast syn::ItemFn) {
            if !is_cfg_test(&item.attrs) {
                syn::visit::visit_item_fn(self, item);
            }
        }
    }
    let mut uses = Uses(std::collections::HashMap::new());
    uses.visit_file(file);
    uses.0
}

/// A path as the file's `use` items resolve it.
struct Resolved {
    segments: Vec<String>,
    /// No `use` explains its first segment, and it isn't a known root: a
    /// glob import's name, or a local item's.
    unexplained: bool,
}

/// Why a crate function is blocking.
#[derive(Debug, Clone)]
enum Reason {
    /// It makes this blocking call itself.
    Makes(String),
    /// It calls this other blocking crate function.
    Calls(String),
}

/// What one synchronous crate function does, as far as the rule cares.
#[derive(Debug, Default)]
struct FnFacts {
    /// The first blocking call it makes itself, untagged.
    makes: Option<String>,
    /// The crate functions it calls, by resolved path.
    calls: Vec<String>,
}

/// One blocking call the rule found, with its line and, for a call into a
/// blocking crate function, the chain down to the I/O.
struct Hit {
    site: Site,
    line: usize,
    chain: Option<String>,
}

/// Walks one file. Run first with no blocking functions known, it collects
/// [`FnFacts`] for the file's synchronous functions. Run again with the
/// crate's blocking functions, it collects blocking calls in async code.
struct FileVisitor<'a> {
    path: &'a str,
    lines: &'a [String],
    /// What the file's `use` items bring into scope.
    aliases: std::collections::HashMap<String, Vec<String>>,
    /// Whether the file imports a trait that reads a handle synchronously.
    sync_reads: bool,
    /// The module being visited: the file's, plus any inline `mod`s.
    module: Vec<String>,
    /// The enclosing `impl` blocks' types, resolved, innermost last.
    impls: Vec<Vec<String>>,
    /// The enclosing functions, innermost last.
    functions: Vec<String>,
    /// Whether the code being visited runs on the async runtime.
    in_async: bool,
    /// The synchronous crate function whose own code is being visited:
    /// not inside an `async` block, nor a closure handed off the runtime.
    owner: Option<String>,
    /// Start lines of the enclosing statements.
    statements: Vec<usize>,
    /// The call directly under an `.await`, which is never blocking.
    awaited: Option<proc_macro2::Span>,
    /// The crate's blocking functions, by resolved path.
    blocking_functions: &'a BTreeMap<String, Reason>,
    /// Where each struct and enum name is defined in the crate.
    types: &'a BTreeMap<String, Vec<String>>,
    facts: BTreeMap<String, FnFacts>,
    found: Vec<Hit>,
}

impl FileVisitor<'_> {
    /// `path` with its first segment expanded through the file's `use`
    /// items, `Self` made the enclosing `impl`'s type, and `self` and
    /// `super` made absolute. A path no `use` explains is taken to start in
    /// the current module: a local item, or a child module's.
    fn resolve(&self, path: &syn::Path) -> Resolved {
        let mut segments: Vec<String> = path
            .segments
            .iter()
            .map(|segment| segment.ident.to_string())
            .collect();
        let first = segments.first().cloned().unwrap_or_default();
        if first == "Self"
            && let Some(ty) = self.impls.last()
        {
            segments.splice(0..1, ty.iter().cloned());
            return Resolved {
                segments,
                unexplained: false,
            };
        }
        let mut unexplained = false;
        if path.leading_colon.is_none()
            && let Some(full) = self.aliases.get(&first)
        {
            segments.splice(0..1, full.iter().cloned());
        } else if !KNOWN_ROOTS.contains(&first.as_str()) && first != "self" && first != "super" {
            unexplained = true;
        }
        if segments.first().is_some_and(|first| first == "self") {
            segments.splice(0..1, self.module.iter().cloned());
        }
        let mut module = self.module.clone();
        let mut up = false;
        while segments.first().is_some_and(|first| first == "super") {
            segments.remove(0);
            module.pop();
            up = true;
        }
        if up {
            segments.splice(0..0, module);
        }
        if unexplained {
            // A glob import (`use super::*`) leaves no alias, so a type
            // defined once, in another module, is taken to be that one:
            // otherwise each file splitting an `impl` names a different
            // type (#1887).
            let mut local = self.module.clone();
            local.push(first.clone());
            match self.types.get(&first).map(Vec::as_slice) {
                Some([defined]) if *defined != local.join("::") => {
                    segments.splice(0..1, defined.split("::").map(str::to_string));
                }
                _ => {
                    segments.splice(0..0, self.module.iter().cloned());
                }
            }
        }
        Resolved {
            segments,
            unexplained,
        }
    }

    /// Whether a call of `function` is a blocking file call.
    fn blocking_path(&self, function: &syn::Path) -> bool {
        let resolved = self.resolve(function);
        let segments = &resolved.segments;
        let Some(last) = segments.last().map(String::as_str) else {
            return false;
        };
        if segments.first().is_some_and(|first| first == "tokio") {
            return false;
        }
        let joined = segments.join("::");
        // `OpenOptions::new`, `DirBuilder::new` and `Permissions::from_mode`
        // only build values; the call that uses them does the I/O.
        let constructor = matches!(last, "new" | "from_mode");
        if (joined.starts_with("std::fs::") || joined.starts_with("std::os::unix::fs::"))
            && !constructor
        {
            return true;
        }
        // A scope blocks until its threads finish; a sleep blocks for its
        // whole duration.
        if joined == "std::thread::scope" || joined == "std::thread::sleep" {
            return true;
        }
        // Binding a Unix socket creates its inode (#1707).
        if joined == "std::os::unix::net::UnixListener::bind" {
            return true;
        }
        if NIX_FILE_CALLS.contains(&last)
            && (segments.iter().any(|segment| segment == "nix")
                || (resolved.unexplained && function.segments.len() == 1))
        {
            return true;
        }
        if BLOCKING_HELPERS.contains(&last) {
            return true;
        }
        // A name no `use` explains: judge it by its shape.
        let second_last = segments
            .len()
            .checked_sub(2)
            .map(|index| segments[index].as_str());
        resolved.unexplained
            && function.segments.len() >= 2
            && (second_last == Some("fs")
                || (second_last == Some("File") && matches!(last, "open" | "create")))
    }

    /// Whether `function` runs a closure argument off the runtime.
    fn off_runtime_function(&self, function: &syn::Path) -> bool {
        let joined = self.resolve(function).segments.join("::");
        OFF_RUNTIME_FUNCTIONS.contains(&joined.as_str())
    }

    /// Whether a method chain starts at a `tokio::fs::OpenOptions::new()`.
    fn starts_at_async_open_options(&self, expr: &syn::Expr) -> bool {
        match expr {
            syn::Expr::MethodCall(call) => self.starts_at_async_open_options(&call.receiver),
            syn::Expr::Call(call) => match call.func.as_ref() {
                syn::Expr::Path(function) => {
                    self.resolve(&function.path).segments.join("::")
                        == "tokio::fs::OpenOptions::new"
                }
                _ => false,
            },
            syn::Expr::Paren(inner) => self.starts_at_async_open_options(&inner.expr),
            _ => false,
        }
    }

    /// What an awaited `base` opens, if it opens a `tokio::fs::File`: the
    /// call as written.
    fn opens_async_file(&self, base: &syn::Expr) -> Option<String> {
        match base {
            syn::Expr::Call(call) => match call.func.as_ref() {
                syn::Expr::Path(function) => {
                    let joined = self.resolve(&function.path).segments.join("::");
                    ASYNC_FILE_OPENERS
                        .contains(&joined.as_str())
                        .then(|| path_text(&function.path))
                }
                _ => None,
            },
            syn::Expr::MethodCall(call)
                if call.method == "open" && self.starts_at_async_open_options(&call.receiver) =>
            {
                Some(".open()".to_string())
            }
            _ => None,
        }
    }

    /// Whether `path`, a type, is `std::fs::File`: through the file's `use`
    /// items, or by its shape (`fs::File`) when no `use` explains it.
    fn names_std_file(&self, path: &syn::Path) -> bool {
        let resolved = self.resolve(path);
        if resolved.segments.join("::") == "std::fs::File" {
            return true;
        }
        let written: Vec<String> = path
            .segments
            .iter()
            .map(|segment| segment.ident.to_string())
            .collect();
        resolved.unexplained && written.ends_with(&["fs".to_string(), "File".to_string()])
    }

    /// Whether dropping a value of type `ty` closes a `std::fs::File` (#2565):
    /// the type is one, or one of its generic arguments owns one
    /// (`BufReader<File>`, `Option<File>`, `io::Result<File>`). Not behind a
    /// reference, which drops nothing, nor inside a `DropOffRuntime`, which
    /// closes on the blocking pool.
    fn owns_std_file(&self, ty: &syn::Type) -> bool {
        match ty {
            syn::Type::Path(path) => {
                if path
                    .path
                    .segments
                    .last()
                    .is_some_and(|last| last.ident == "DropOffRuntime")
                {
                    return false;
                }
                if self.names_std_file(&path.path) {
                    return true;
                }
                path.path.segments.iter().any(|segment| {
                    let syn::PathArguments::AngleBracketed(arguments) = &segment.arguments else {
                        return false;
                    };
                    arguments.args.iter().any(|argument| {
                        matches!(argument, syn::GenericArgument::Type(inner) if self.owns_std_file(inner))
                    })
                })
            }
            syn::Type::Tuple(tuple) => tuple.elems.iter().any(|inner| self.owns_std_file(inner)),
            syn::Type::Array(array) => self.owns_std_file(&array.elem),
            syn::Type::Paren(inner) => self.owns_std_file(&inner.elem),
            syn::Type::Group(inner) => self.owns_std_file(&inner.elem),
            _ => false,
        }
    }

    /// Whether `expr`'s value is a `std::fs::File` it opens: a `File::open`
    /// or `File::create`, an `OpenOptions` chain's `.open()`, or one of
    /// those behind `?`, `Ok(..)` or an error mapping, as a block's last
    /// expression.
    fn opens_std_file(&self, expr: &syn::Expr) -> bool {
        match expr {
            syn::Expr::Block(block) => match block.block.stmts.last() {
                Some(syn::Stmt::Expr(tail, None)) => self.opens_std_file(tail),
                _ => false,
            },
            syn::Expr::Try(inner) => self.opens_std_file(&inner.expr),
            syn::Expr::Paren(inner) => self.opens_std_file(&inner.expr),
            syn::Expr::MethodCall(call)
                if PASS_THROUGH_METHODS.contains(&call.method.to_string().as_str()) =>
            {
                self.opens_std_file(&call.receiver)
            }
            syn::Expr::MethodCall(call) => {
                call.method == "open" && self.starts_at_open_options(&call.receiver)
            }
            syn::Expr::Call(call) => {
                let syn::Expr::Path(function) = call.func.as_ref() else {
                    return false;
                };
                if function.path.is_ident("Ok") {
                    return call.args.len() == 1
                        && call
                            .args
                            .first()
                            .is_some_and(|value| self.opens_std_file(value));
                }
                let written: Vec<String> = function
                    .path
                    .segments
                    .iter()
                    .map(|segment| segment.ident.to_string())
                    .collect();
                let resolved = self.resolve(&function.path);
                let joined = resolved.segments.join("::");
                joined == "std::fs::File::open"
                    || joined == "std::fs::File::create"
                    || (resolved.unexplained
                        && matches!(written.as_slice(), [.., ty, opener]
                            if ty == "File" && (opener == "open" || opener == "create")))
            }
            _ => false,
        }
    }

    /// Note each by-value parameter of an async function or closure whose
    /// drop closes a `std::fs::File` at the end of the call, on the worker
    /// (#2565). A parameter named in `handed_off` went to a closure on the
    /// blocking pool, which closes it there.
    fn record_owned_parameters<'p>(
        &mut self,
        parameters: impl Iterator<Item = &'p syn::PatType>,
        handed_off: &BTreeSet<String>,
    ) {
        for parameter in parameters {
            let name = binding_name(&parameter.pat);
            if self.owns_std_file(&parameter.ty) && !handed_off.contains(&name) {
                self.record_in_async(format!("{name}: {STD_FILE_DROPPED}"), parameter.span());
            }
        }
    }

    /// The names that code `walk` visits hands to a closure run off the
    /// runtime: a file moved into `spawn_blocking(move || ..)` is dropped
    /// on the blocking pool, not where the async code would drop it. It
    /// counts a name the closure mentions anywhere in the body, so a file
    /// handed off on one branch and dropped on another passes: without
    /// types, the rule can't follow moves.
    fn handed_off(&self, walk: impl FnOnce(&mut HandedOff<'_, '_>)) -> BTreeSet<String> {
        let mut finder = HandedOff {
            visitor: self,
            names: BTreeSet::new(),
        };
        walk(&mut finder);
        finder.names
    }

    /// Whether a method chain starts at a `std::fs::OpenOptions::new()`.
    fn starts_at_open_options(&self, expr: &syn::Expr) -> bool {
        match expr {
            syn::Expr::MethodCall(call) => self.starts_at_open_options(&call.receiver),
            syn::Expr::Call(call) => match call.func.as_ref() {
                syn::Expr::Path(function) => {
                    let resolved = self.resolve(&function.path);
                    let joined = resolved.segments.join("::");
                    joined == "std::fs::OpenOptions::new"
                        || (resolved.unexplained && joined.ends_with("OpenOptions::new"))
                }
                _ => false,
            },
            syn::Expr::Paren(inner) => self.starts_at_open_options(&inner.expr),
            _ => false,
        }
    }

    /// Whether a method chain starts at `std::thread::Builder::new()`.
    fn starts_at_thread_builder(&self, expr: &syn::Expr) -> bool {
        match expr {
            syn::Expr::MethodCall(call) => self.starts_at_thread_builder(&call.receiver),
            syn::Expr::Call(call) => match call.func.as_ref() {
                syn::Expr::Path(function) => {
                    self.resolve(&function.path).segments.join("::") == "std::thread::Builder::new"
                }
                _ => false,
            },
            _ => false,
        }
    }

    /// Whether a method call runs its closure argument off the runtime.
    fn off_runtime_method(&self, call: &syn::ExprMethodCall) -> bool {
        let method = call.method.to_string();
        if OFF_RUNTIME_METHODS.contains(&method.as_str()) {
            return true;
        }
        if method == "spawn" && self.starts_at_thread_builder(&call.receiver) {
            return true;
        }
        let on_self = matches!(call.receiver.as_ref(), syn::Expr::Path(receiver) if receiver.path.is_ident("self"));
        on_self
            && self
                .impls
                .last()
                .and_then(|ty| ty.last())
                .is_some_and(|ty| {
                    OFF_RUNTIME_SELF_METHODS.contains(&(ty.as_str(), method.as_str()))
                })
    }

    fn tagged(&self, start: usize, end: usize) -> bool {
        let justified = |line: &str| {
            line.split_once(TAG)
                .is_some_and(|(_, why)| !why.trim().is_empty())
        };
        let line = |number: usize| self.lines.get(number - 1).map(String::as_str);
        if (start..=end).filter_map(line).any(justified) {
            return true;
        }
        let mut above = start.saturating_sub(1);
        while above > 0 {
            let Some(text) = line(above) else { break };
            if !text.trim_start().starts_with("//") {
                break;
            }
            if justified(text) {
                return true;
            }
            above -= 1;
        }
        false
    }

    /// Note a call that blocks if it isn't awaited or tagged: `call` as
    /// written, and `callee`, the blocking crate function it calls, if
    /// that's what it is. In async code it's a hit. In a synchronous crate
    /// function's own code it makes that function blocking.
    fn record(&mut self, call: String, span: proc_macro2::Span, callee: Option<String>) {
        if !self.in_async && self.owner.is_none() {
            return;
        }
        if self
            .awaited
            .is_some_and(|awaited| format!("{awaited:?}") == format!("{span:?}"))
        {
            return;
        }
        let end = span.start().line;
        let start = self.statements.last().copied().unwrap_or(end);
        if self.tagged(start, end) {
            return;
        }
        if !self.in_async {
            if let Some(owner) = &self.owner {
                let facts = self.facts.entry(owner.clone()).or_default();
                match callee {
                    Some(callee) => facts.calls.push(callee),
                    None => {
                        facts.makes.get_or_insert(call);
                    }
                }
            }
            return;
        }
        if callee
            .as_ref()
            .is_some_and(|callee| !self.blocking_functions.contains_key(callee))
        {
            return;
        }
        let chain = callee.map(|callee| explain(self.blocking_functions, &callee));
        self.push_hit(call, end, chain);
    }

    fn push_hit(&mut self, call: String, line: usize, chain: Option<String>) {
        let function = self.functions.join("::");
        self.found.push(Hit {
            site: Site {
                path: self.path.to_string(),
                function,
                call,
            },
            line,
            chain,
        });
    }

    /// Note a call that blocks only in async code, awaited or not, unless
    /// it's tagged: a read on a handle, or a file opened where its drop
    /// will close it.
    fn record_in_async(&mut self, call: String, span: proc_macro2::Span) {
        if !self.in_async {
            return;
        }
        let end = span.start().line;
        let start = self.statements.last().copied().unwrap_or(end);
        if !self.tagged(start, end) {
            self.push_hit(call, end, None);
        }
    }

    /// Visit a function's body: `key` names it if it is a synchronous
    /// crate function the fixed point should know about.
    fn with_function(
        &mut self,
        name: String,
        is_async: bool,
        key: Option<String>,
        visit: impl FnOnce(&mut Self),
    ) {
        let outer = (self.in_async, self.owner.take());
        self.functions.push(name);
        self.in_async = is_async;
        self.owner = if is_async { None } else { key };
        visit(self);
        (self.in_async, self.owner) = outer;
        self.functions.pop();
    }

    /// Visit async code: an `async` block or closure, which belongs to no
    /// synchronous function even when one builds it.
    fn as_async(&mut self, visit: impl FnOnce(&mut Self)) {
        let outer = (self.in_async, self.owner.take());
        self.in_async = true;
        visit(self);
        (self.in_async, self.owner) = outer;
    }

    /// Visit closure arguments of an off-runtime call as synchronous code
    /// that no function on the runtime runs.
    ///
    /// A closure that returns a `std::fs::File` hands it back to the async
    /// code, which then closes it wherever it drops it (#2565): `caller`,
    /// the function or method that runs it, names that hit.
    fn visit_args_off_runtime<'ast>(
        &mut self,
        args: impl Iterator<Item = &'ast syn::Expr>,
        off_runtime: bool,
        caller: &str,
    ) {
        for arg in args {
            if off_runtime
                && let syn::Expr::Closure(closure) = arg
                && closure.asyncness.is_none()
            {
                let returns_file = match &closure.output {
                    syn::ReturnType::Type(_, ty) => self.owns_std_file(ty),
                    syn::ReturnType::Default => self.opens_std_file(&closure.body),
                };
                if returns_file {
                    self.record_in_async(format!("{caller} -> {STD_FILE_DROPPED}"), closure.span());
                }
                let outer = (self.in_async, self.owner.take());
                self.in_async = false;
                self.visit_expr(arg);
                (self.in_async, self.owner) = outer;
            } else {
                self.visit_expr(arg);
            }
        }
    }

    /// Visit an expression something awaits: an `.await`'s base, a
    /// `select!` arm's future, a `join!` argument.
    fn visit_awaited(&mut self, base: &syn::Expr) {
        if let Some(call) = self.opens_async_file(base) {
            self.record_in_async(format!("{call}{CLOSED_WHERE_DROPPED}"), base.span());
        }
        let outer = self.awaited;
        self.awaited = match base {
            syn::Expr::Call(call) => Some(call.span()),
            syn::Expr::MethodCall(call) => Some(call.span()),
            _ => None,
        };
        self.visit_expr(base);
        self.awaited = outer;
    }
}

/// Finds the names a body hands to closures that run off the runtime, for
/// [`FileVisitor::handed_off`].
struct HandedOff<'v, 'a> {
    visitor: &'v FileVisitor<'a>,
    names: BTreeSet<String>,
}

impl HandedOff<'_, '_> {
    fn note_closures<'e>(&mut self, args: impl Iterator<Item = &'e syn::Expr>) {
        for arg in args {
            if let syn::Expr::Closure(closure) = arg
                && closure.asyncness.is_none()
            {
                let mut mentions = Mentions::default();
                for input in &closure.inputs {
                    mentions.visit_pat(input);
                }
                mentions.visit_expr(&closure.body);
                // A name the closure binds itself is its own, not the
                // async code's: `let file = tempfile()?` inside it.
                let outer = mentions.names.difference(&mentions.bound);
                self.names.extend(outer.cloned());
            }
        }
    }
}

impl<'ast> Visit<'ast> for HandedOff<'_, '_> {
    fn visit_expr_call(&mut self, call: &'ast syn::ExprCall) {
        if let syn::Expr::Path(function) = call.func.as_ref()
            && self.visitor.off_runtime_function(&function.path)
        {
            self.note_closures(call.args.iter());
        }
        syn::visit::visit_expr_call(self, call);
    }

    fn visit_expr_method_call(&mut self, call: &'ast syn::ExprMethodCall) {
        if self.visitor.off_runtime_method(call) {
            self.note_closures(call.args.iter());
        }
        syn::visit::visit_expr_method_call(self, call);
    }
}

/// The single-segment names an expression mentions (`file` in
/// `drop(file)` or `file.sync_all()`), and the names it binds.
#[derive(Default)]
struct Mentions {
    names: BTreeSet<String>,
    bound: BTreeSet<String>,
}

impl<'ast> Visit<'ast> for Mentions {
    fn visit_expr_path(&mut self, path: &'ast syn::ExprPath) {
        if let Some(name) = path.path.get_ident() {
            self.names.insert(name.to_string());
        }
    }

    fn visit_pat_ident(&mut self, pattern: &'ast syn::PatIdent) {
        self.bound.insert(pattern.ident.to_string());
        syn::visit::visit_pat_ident(self, pattern);
    }
}

/// The name a pattern binds, for a hit's text: `file` for `mut file`, `_`
/// for anything that isn't a single name.
fn binding_name(pattern: &syn::Pat) -> String {
    match pattern {
        syn::Pat::Ident(binding) => binding.ident.to_string(),
        _ => "_".to_string(),
    }
}

/// A signature's typed parameters: every one but `self`.
fn typed_inputs(signature: &syn::Signature) -> impl Iterator<Item = &syn::PatType> {
    signature.inputs.iter().filter_map(|input| match input {
        syn::FnArg::Typed(parameter) => Some(parameter),
        syn::FnArg::Receiver(_) => None,
    })
}

/// The chain from a blocking crate function down to its blocking call:
/// `crate::a::load -> crate::a::read_raw -> std::fs::read`.
fn explain(blocking: &BTreeMap<String, Reason>, function: &str) -> String {
    let mut chain = vec![function.to_string()];
    let mut next = function.to_string();
    // Each function was marked blocking after the one it calls, so the
    // chain ends; the bound is only a guard.
    for _ in 0..=blocking.len() {
        match blocking.get(&next) {
            Some(Reason::Calls(callee)) => {
                chain.push(callee.clone());
                next = callee.clone();
            }
            Some(Reason::Makes(call)) => {
                chain.push(call.clone());
                break;
            }
            None => break,
        }
    }
    chain.join(" -> ")
}

/// The crate's blocking functions: those that make a blocking call
/// themselves, then, until nothing changes, those that call one. This is a
/// fixed point: each round can only add functions, and there are finitely
/// many, so it stops.
fn blocking_functions(facts: &BTreeMap<String, FnFacts>) -> BTreeMap<String, Reason> {
    let mut blocking: BTreeMap<String, Reason> = facts
        .iter()
        .filter_map(|(function, facts)| {
            let call = facts.makes.clone()?;
            Some((function.clone(), Reason::Makes(call)))
        })
        .collect();
    loop {
        let mut added = Vec::new();
        for (function, facts) in facts {
            if blocking.contains_key(function) {
                continue;
            }
            if let Some(callee) = facts
                .calls
                .iter()
                .find(|callee| blocking.contains_key(*callee))
            {
                added.push((function.clone(), Reason::Calls(callee.clone())));
            }
        }
        if added.is_empty() {
            return blocking;
        }
        blocking.extend(added);
    }
}

impl<'ast> Visit<'ast> for FileVisitor<'_> {
    fn visit_item_fn(&mut self, item: &'ast syn::ItemFn) {
        if is_cfg_test(&item.attrs) {
            return;
        }
        let is_async = item.sig.asyncness.is_some();
        let name = item.sig.ident.to_string();
        let mut key = self.module.clone();
        key.push(name.clone());
        self.with_function(name, is_async, Some(key.join("::")), |this| {
            let handed_off = this.handed_off(|finder| finder.visit_block(&item.block));
            this.record_owned_parameters(typed_inputs(&item.sig), &handed_off);
            this.visit_block(&item.block);
        });
    }

    fn visit_impl_item_fn(&mut self, item: &'ast syn::ImplItemFn) {
        if is_cfg_test(&item.attrs) {
            return;
        }
        let is_async = item.sig.asyncness.is_some();
        let name = item.sig.ident.to_string();
        let key = self
            .impls
            .last()
            .map(|ty| format!("{}::{name}", ty.join("::")));
        self.with_function(name, is_async, key, |this| {
            let handed_off = this.handed_off(|finder| finder.visit_block(&item.block));
            this.record_owned_parameters(typed_inputs(&item.sig), &handed_off);
            this.visit_block(&item.block);
        });
    }

    fn visit_trait_item_fn(&mut self, item: &'ast syn::TraitItemFn) {
        if is_cfg_test(&item.attrs) {
            return;
        }
        let Some(block) = &item.default else {
            return;
        };
        let is_async = item.sig.asyncness.is_some();
        self.with_function(item.sig.ident.to_string(), is_async, None, |this| {
            let handed_off = this.handed_off(|finder| finder.visit_block(block));
            this.record_owned_parameters(typed_inputs(&item.sig), &handed_off);
            this.visit_block(block);
        });
    }

    fn visit_item_mod(&mut self, item: &'ast syn::ItemMod) {
        if is_cfg_test(&item.attrs) {
            return;
        }
        self.module.push(item.ident.to_string());
        syn::visit::visit_item_mod(self, item);
        self.module.pop();
    }

    fn visit_item_impl(&mut self, item: &'ast syn::ItemImpl) {
        if is_cfg_test(&item.attrs) {
            return;
        }
        let ty = match item.self_ty.as_ref() {
            syn::Type::Path(path) => self.resolve(&path.path).segments,
            _ => Vec::new(),
        };
        self.impls.push(ty);
        syn::visit::visit_item_impl(self, item);
        self.impls.pop();
    }

    fn visit_stmt(&mut self, stmt: &'ast syn::Stmt) {
        let attrs = match stmt {
            syn::Stmt::Local(local) => local.attrs.as_slice(),
            syn::Stmt::Macro(mac) => mac.attrs.as_slice(),
            _ => &[],
        };
        if is_cfg_test(attrs) {
            return;
        }
        self.statements.push(stmt.span().start().line);
        syn::visit::visit_stmt(self, stmt);
        self.statements.pop();
    }

    fn visit_local(&mut self, local: &'ast syn::Local) {
        if let syn::Pat::Type(typed) = &local.pat
            && self.owns_std_file(&typed.ty)
        {
            let name = binding_name(&typed.pat);
            self.record_in_async(format!("{name}: {STD_FILE_DROPPED}"), typed.span());
        }
        syn::visit::visit_local(self, local);
    }

    fn visit_expr(&mut self, expr: &'ast syn::Expr) {
        let attrs: &[syn::Attribute] = match expr {
            syn::Expr::Block(inner) => &inner.attrs,
            syn::Expr::If(inner) => &inner.attrs,
            syn::Expr::Call(inner) => &inner.attrs,
            syn::Expr::MethodCall(inner) => &inner.attrs,
            syn::Expr::Await(inner) => &inner.attrs,
            _ => &[],
        };
        if is_cfg_test(attrs) {
            return;
        }
        syn::visit::visit_expr(self, expr);
    }

    fn visit_expr_async(&mut self, block: &'ast syn::ExprAsync) {
        self.as_async(|this| syn::visit::visit_expr_async(this, block));
    }

    fn visit_expr_closure(&mut self, closure: &'ast syn::ExprClosure) {
        if closure.asyncness.is_some() {
            self.as_async(|this| {
                let handed_off = this.handed_off(|finder| finder.visit_expr(&closure.body));
                let parameters = closure.inputs.iter().filter_map(|input| match input {
                    syn::Pat::Type(parameter) => Some(parameter),
                    _ => None,
                });
                this.record_owned_parameters(parameters, &handed_off);
                syn::visit::visit_expr_closure(this, closure);
            });
        } else {
            // A synchronous closure in async code usually runs inline (an
            // iterator adapter, say), so it inherits its context.
            syn::visit::visit_expr_closure(self, closure);
        }
    }

    fn visit_expr_await(&mut self, expr: &'ast syn::ExprAwait) {
        self.visit_awaited(&expr.base);
    }

    fn visit_expr_call(&mut self, call: &'ast syn::ExprCall) {
        let awaited = self.awaited.take();
        let mut off_runtime = false;
        if let syn::Expr::Path(function) = call.func.as_ref() {
            off_runtime = self.off_runtime_function(&function.path);
            let callee = self.resolve(&function.path).segments;
            let joined = callee.join("::");
            if HANDLE_READ_FUNCTIONS.contains(&joined.as_str()) {
                self.record_in_async(path_text(&function.path), call.span());
            } else if CLOSED_WHERE_DROPPED_CALLS.contains(&joined.as_str()) {
                let call_text = format!("{}{CLOSED_WHERE_DROPPED}", path_text(&function.path));
                self.record_in_async(call_text, call.span());
            }
            let blocking = self.blocking_path(&function.path);
            if blocking || callee.first().is_some_and(|root| root == "crate") {
                self.awaited = awaited;
                let callee = (!blocking).then(|| callee.join("::"));
                self.record(path_text(&function.path), call.span(), callee);
                self.awaited = None;
            }
        }
        self.visit_expr(&call.func);
        let caller = match call.func.as_ref() {
            syn::Expr::Path(function) => function
                .path
                .segments
                .last()
                .map(|segment| segment.ident.to_string())
                .unwrap_or_default(),
            _ => String::new(),
        };
        self.visit_args_off_runtime(call.args.iter(), off_runtime, &caller);
    }

    fn visit_expr_method_call(&mut self, call: &'ast syn::ExprMethodCall) {
        let awaited = self.awaited.take();
        let method = call.method.to_string();
        let blocking = BLOCKING_METHODS.contains(&method.as_str())
            || BLOCKING_HELPERS.contains(&method.as_str())
            || (method == "open" && self.starts_at_open_options(&call.receiver));
        let on_self = matches!(call.receiver.as_ref(), syn::Expr::Path(receiver) if receiver.path.is_ident("self"));
        // `.read(buf)` takes a buffer; a lock's `.read()` takes nothing, and
        // an `OpenOptions`' `.read(true)` a literal.
        let handle_read = self.sync_reads
            && (HANDLE_READ_METHODS.contains(&method.as_str())
                || (method == "read"
                    && call.args.len() == 1
                    && !matches!(call.args.first(), Some(syn::Expr::Lit(_)))));
        if blocking {
            self.awaited = awaited;
            self.record(format!(".{method}()"), call.span(), None);
            self.awaited = None;
        } else if handle_read && self.in_async {
            // An awaited read is an `AsyncReadExt` future.
            let is_awaited = awaited
                .is_some_and(|awaited| format!("{awaited:?}") == format!("{:?}", call.span()));
            if !is_awaited {
                self.record_in_async(format!(".{method}()"), call.span());
            }
        } else if on_self && let Some(ty) = self.impls.last().filter(|ty| !ty.is_empty()) {
            // The enclosing `impl` names the receiver's type, so `self.m()`
            // is `<impl type>::m`, like `Self::m(self)` (#1887).
            let callee = format!("{}::{method}", ty.join("::"));
            self.awaited = awaited;
            self.record(format!("self.{method}()"), call.span(), Some(callee));
            self.awaited = None;
        }
        self.visit_expr(&call.receiver);
        let off_runtime = self.off_runtime_method(call);
        self.visit_args_off_runtime(call.args.iter(), off_runtime, &method);
    }

    /// `syn` leaves a macro's arguments as tokens; `macro_args` parses the
    /// ones it can. The parsed expressions are owned by this function, not
    /// by the file's syntax tree, so they don't live for `'ast`. That's
    /// fine: this impl is for every `'ast`, and visiting them picks the
    /// shorter lifetime of the local borrow.
    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        if let Some(name) = mac
            .path
            .segments
            .last()
            .map(|segment| segment.ident.to_string())
            && PRINT_MACROS.contains(&name.as_str())
            && runs_in_bun(self.path)
        {
            self.record(format!("{name}!"), mac.span(), None);
        }
        match macro_args(mac) {
            MacroArgs::Select(arms) => {
                for arm in &arms {
                    if let Some(future) = &arm.future {
                        self.visit_awaited(future);
                    }
                    if let Some(condition) = &arm.condition {
                        self.visit_expr(condition);
                    }
                    self.visit_expr(&arm.body);
                }
            }
            MacroArgs::Join(futures) => {
                for future in &futures {
                    self.visit_awaited(future);
                }
            }
            MacroArgs::Other(args) => {
                for arg in &args {
                    self.visit_expr(arg);
                }
            }
        }
    }
}

/// One source file, parsed.
struct ParsedFile<'a> {
    path: &'a str,
    lines: Vec<String>,
    file: syn::File,
}

/// Collects where each struct and enum is defined, outside test code.
struct TypeIndex {
    module: Vec<String>,
    types: BTreeMap<String, Vec<String>>,
}

impl TypeIndex {
    fn define(&mut self, name: &syn::Ident) {
        let mut path = self.module.clone();
        path.push(name.to_string());
        self.types
            .entry(name.to_string())
            .or_default()
            .push(path.join("::"));
    }
}

impl<'ast> Visit<'ast> for TypeIndex {
    fn visit_item_mod(&mut self, item: &'ast syn::ItemMod) {
        if is_cfg_test(&item.attrs) {
            return;
        }
        self.module.push(item.ident.to_string());
        syn::visit::visit_item_mod(self, item);
        self.module.pop();
    }

    fn visit_item_struct(&mut self, item: &'ast syn::ItemStruct) {
        if !is_cfg_test(&item.attrs) {
            self.define(&item.ident);
        }
    }

    fn visit_item_enum(&mut self, item: &'ast syn::ItemEnum) {
        if !is_cfg_test(&item.attrs) {
            self.define(&item.ident);
        }
    }
}

fn visit_file<'a>(
    parsed: &'a ParsedFile<'a>,
    blocking_functions: &'a BTreeMap<String, Reason>,
    types: &'a BTreeMap<String, Vec<String>>,
) -> FileVisitor<'a> {
    let aliases = use_aliases(&parsed.file);
    let sync_reads = aliases
        .values()
        .any(|path| SYNC_READ_TRAITS.contains(&path.join("::").as_str()));
    let mut visitor = FileVisitor {
        path: parsed.path,
        lines: &parsed.lines,
        aliases,
        sync_reads,
        module: module_of(parsed.path),
        impls: Vec::new(),
        functions: Vec::new(),
        in_async: false,
        owner: None,
        statements: Vec::new(),
        awaited: None,
        blocking_functions,
        types,
        facts: BTreeMap::new(),
        found: Vec::new(),
    };
    visitor.visit_file(&parsed.file);
    visitor
}

/// Every blocking call in async code in a set of `(path, text)` source
/// files, read as one crate: a first pass finds the blocking functions, a
/// second the calls.
fn sites_in_files(files: &[(String, String)]) -> Vec<Hit> {
    let parsed: Vec<ParsedFile> = files
        .iter()
        .map(|(path, text)| ParsedFile {
            path,
            lines: text.lines().map(str::to_string).collect(),
            file: syn::parse_file(text)
                .unwrap_or_else(|error| panic!("{path} does not parse: {error}")),
        })
        .collect();
    let mut index = TypeIndex {
        module: Vec::new(),
        types: BTreeMap::new(),
    };
    for file in &parsed {
        index.module = module_of(file.path);
        index.visit_file(&file.file);
    }
    let types = index.types;
    let none = BTreeMap::new();
    let mut facts = BTreeMap::new();
    for file in &parsed {
        facts.extend(visit_file(file, &none, &types).facts);
    }
    let blocking = blocking_functions(&facts);
    parsed
        .iter()
        .flat_map(|file| visit_file(file, &blocking, &types).found)
        .collect()
}

/// Every `.rs` file under `src/` that isn't test-only by its path.
pub(crate) fn source_files(root: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut directories = vec![root.join("src")];
    while let Some(directory) = directories.pop() {
        for entry in std::fs::read_dir(&directory).unwrap() {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            if path.is_dir() {
                if name != "tests" {
                    directories.push(path);
                }
            } else if path.extension().is_some_and(|extension| extension == "rs")
                && name != "tests.rs"
                && !name.ends_with("_tests.rs")
            {
                files.push(path);
            }
        }
    }
    files.sort();
    files
}

/// How many of each site the whole crate has, and where each one is: its
/// lines, and the chain down to the I/O for a call into a blocking crate
/// function.
fn crate_sites() -> (BTreeMap<Site, usize>, BTreeMap<Site, Vec<String>>) {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let files: Vec<(String, String)> = source_files(root)
        .into_iter()
        .map(|file| {
            let relative = file.strip_prefix(root).unwrap().display().to_string();
            (relative, std::fs::read_to_string(&file).unwrap())
        })
        .collect();
    let mut counts = BTreeMap::new();
    let mut places: BTreeMap<Site, Vec<String>> = BTreeMap::new();
    for hit in sites_in_files(&files) {
        *counts.entry(hit.site.clone()).or_default() += 1;
        let place = match hit.chain {
            Some(chain) => format!("line {}, via {chain}", hit.line),
            None => format!("line {}", hit.line),
        };
        places.entry(hit.site).or_default().push(place);
    }
    (counts, places)
}

/// The baseline file's form: one entry per site, with how many there are.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct BaselineEntry {
    path: String,
    function: String,
    call: String,
    count: usize,
}

fn read_baseline(root: &Path) -> BTreeMap<Site, usize> {
    let text = std::fs::read_to_string(root.join(BASELINE)).unwrap();
    let entries: Vec<BaselineEntry> = serde_json::from_str(&text).unwrap();
    entries
        .into_iter()
        .map(|entry| {
            (
                Site {
                    path: entry.path,
                    function: entry.function,
                    call: entry.call,
                },
                entry.count,
            )
        })
        .collect()
}

#[test]
fn no_new_blocking_file_call_runs_directly_in_async_code() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let (found, places) = crate_sites();
    let baseline = read_baseline(root);
    if std::env::var_os("RELIABURGER_WRITE_BLOCKING_BASELINE").is_some() {
        let entries: Vec<BaselineEntry> = found
            .iter()
            .map(|(site, count)| BaselineEntry {
                path: site.path.clone(),
                function: site.function.clone(),
                call: site.call.clone(),
                count: *count,
            })
            .collect();
        let mut text = serde_json::to_string_pretty(&entries).unwrap();
        text.push('\n');
        std::fs::write(root.join(BASELINE), text).unwrap();
        return;
    }
    let new: Vec<String> = found
        .iter()
        .filter(|(site, count)| baseline.get(*site).is_none_or(|allowed| *count > allowed))
        .map(|(site, _)| format!("{site} ({})", places[site].join("; ")))
        .collect();
    assert!(
        new.is_empty(),
        "{} blocking file call(s) run directly in async code, on a runtime worker. \
         Under writeback one can hold the worker for seconds, and whatever task is \
         queued there waits too, the agent loop included (#1857). Move the call into \
         `tokio::task::spawn_blocking(move || ..)`, use the `tokio::fs` equivalent, or, \
         if it can't block for long, tag its statement `// {TAG} <why>`:\n{}",
        new.len(),
        new.join("\n")
    );
    let fixed: Vec<String> = baseline
        .iter()
        .filter(|(site, allowed)| found.get(*site).is_none_or(|count| count < *allowed))
        .map(|(site, _)| site.to_string())
        .collect();
    assert!(
        fixed.is_empty(),
        "{} baseline site(s) in {BASELINE} are gone or fewer. The list may only \
         shrink: rerun with RELIABURGER_WRITE_BLOCKING_BASELINE=1 to drop them:\n{}",
        fixed.len(),
        fixed.join("\n")
    );
}

/// `(function, call)` for each site the rule finds in `source`, read as
/// the file at `path`.
fn found_in(path: &str, source: &str) -> Vec<(String, String)> {
    sites_in_files(&[(path.to_string(), source.to_string())])
        .into_iter()
        .map(|hit| (hit.site.function, hit.site.call))
        .collect()
}

fn pairs(expected: &[(&str, &str)]) -> Vec<(String, String)> {
    expected
        .iter()
        .map(|(function, call)| (function.to_string(), call.to_string()))
        .collect()
}

#[test]
fn the_rule_flags_unawaited_file_calls_in_async_code_only() {
    let source = r#"
        async fn reads(path: &Path) {
            let bytes = std::fs::read(path);
            let file = tokio::fs::File::open(path).await;
            let text = tokio::fs::read_to_string(path).await;
            let opened = File::open(path);
            let options = OpenOptions::new().write(true).open(path);
            file.sync_all();
            other.sync_all().await;
            data_start(&file, 0);
            nix::unistd::lseek(&file, 0, Whence::SeekData);
            let joined = tokio::task::spawn_blocking(move || std::fs::read(path)).await;
            // BLOCKING-OK: a sysfs read, answered from memory
            let tagged = std::fs::read_to_string("/sys/x");
            // BLOCKING-OK:
            let untagged = std::fs::metadata(path);
            let inline: Vec<_> = paths.iter().map(|p| std::fs::read(p)).collect();
            std::thread::spawn(move || std::fs::remove_file(path));
            let block = async { std::fs::write(path, b"x") };
        }
        fn sync_code(path: &Path) {
            std::fs::read(path);
        }
        impl Store {
            async fn method(&self) {
                self.helper();
                read_retained(&self.path);
            }
        }
        #[cfg(test)]
        mod tests {
            async fn ignored() { std::fs::read("x"); }
        }
    "#;
    assert_eq!(
        found_in("src/x.rs", source),
        pairs(&[
            ("reads", "std::fs::read"),
            // Awaited, so not a blocking open, but its drop closes the file
            // on the worker (#2565).
            ("reads", "tokio::fs::File::open (closed where it's dropped)"),
            ("reads", "File::open"),
            ("reads", ".open()"),
            ("reads", ".sync_all()"),
            ("reads", "data_start"),
            ("reads", "nix::unistd::lseek"),
            // A tag with no reason doesn't count.
            ("reads", "std::fs::metadata"),
            // An iterator's closure runs inline.
            ("reads", "std::fs::read"),
            ("reads", "std::fs::write"),
            ("method", "read_retained"),
        ])
    );
}

/// Each way a blocking call used to slip past the rule, by renaming what
/// it calls or by borrowing an exempt name.
#[test]
fn the_rule_sees_through_use_aliases_and_borrowed_names() {
    let source = r#"
        use std::fs as filesystem;
        use std::fs::read as slurp;
        use std::fs::{self as disk, File as Handle, OpenOptions as Options};
        use tokio::fs::File as AsyncFile;
        use tokio::task::spawn_blocking as offload;
        use nix::unistd::lseek as seek;
        use std::thread;
        async fn dodges(path: &Path) {
            filesystem::read(path);
            slurp(path);
            disk::write(path, b"x");
            Handle::open(path);
            Options::new().read(true).open(path);
            seek(&file, 0, Whence::SeekData);
            AsyncFile::open(path);
            offload(move || std::fs::read(path)).await;
            thread::spawn(move || std::fs::read(path));
            thread::Builder::new().spawn(move || std::fs::read(path));
            thread::scope(|s| { s.spawn(|| std::fs::read(path)); });
            claim.spawn_blocking(move || std::fs::read(path)).await;
            scope(|| std::fs::read(path));
            run(|| std::fs::read(path));
            blocking(|| std::fs::read(path)).await;
            self.run(|| std::fs::read(path)).await;
            other.run(|| std::fs::read(path)).await;
        }
        impl ProcessControl {
            async fn forget(&self) {
                self.run(|| std::fs::read(path)).await;
            }
        }
    "#;
    assert_eq!(
        found_in("src/x.rs", source),
        pairs(&[
            ("dodges", "filesystem::read"),
            ("dodges", "slurp"),
            ("dodges", "disk::write"),
            ("dodges", "Handle::open"),
            ("dodges", ".open()"),
            ("dodges", "seek"),
            // A scope blocks its caller until its threads finish, and its
            // closure runs on the caller.
            ("dodges", "thread::scope"),
            ("dodges", "std::fs::read"),
            // A local function named like an exemption is no exemption.
            ("dodges", "std::fs::read"),
            ("dodges", "std::fs::read"),
            ("dodges", "std::fs::read"),
            // `run` is exempt only as ProcessControl's own, on `self`.
            ("dodges", "std::fs::read"),
            ("dodges", "std::fs::read"),
        ])
    );

    // The executor pool's own `blocking` is a real wrapper, there and
    // wherever it is imported.
    let pool = "async fn start(path: &Path) { blocking(move || std::fs::read(path)).await; }";
    assert!(found_in("src/bun/reusable_executor/pool.rs", pool).is_empty());
    let importer = "use crate::bun::reusable_executor::pool::blocking;\n\
                    async fn go(path: &Path) { blocking(move || std::fs::read(path)).await; }";
    assert!(found_in("src/bun/other.rs", importer).is_empty());
    let parent = "async fn go(path: &Path) { super::blocking(move || std::fs::read(path)).await; }";
    assert!(found_in("src/bun/reusable_executor/pool/child.rs", parent).is_empty());
}

/// The upgrade manager's synchronous status reads are flagged in async
/// code by name, since the rule can't know a method's receiver; the async
/// versions pass (#2915).
#[test]
fn the_rule_flags_the_upgrade_managers_sync_reads_in_async_code() {
    let source = r#"
        async fn answer(manager: Arc<UpgradeManager>) {
            manager.status_blocking();
            manager.upgrade_in_flight();
            manager.status().await;
            manager.reverted_upgrade_ids().await;
            manager.upgrade_in_flight_off_runtime().await;
        }
        fn sync_code(manager: &UpgradeManager) {
            manager.status_blocking();
        }
    "#;
    assert_eq!(
        found_in("src/bun/x.rs", source),
        pairs(&[
            ("answer", ".status_blocking()"),
            ("answer", ".upgrade_in_flight()"),
        ])
    );
}

/// A sync function that does blocking I/O makes every caller blocking,
/// however many calls deep the I/O is (#1860).
#[test]
fn the_rule_follows_sync_helpers_that_block() {
    let source = r#"
        use std::fs;
        fn bottom(path: &Path) -> Vec<u8> { fs::read(path).unwrap() }
        fn middle(path: &Path) -> Vec<u8> { bottom(path) }
        fn pure(x: u32) -> u32 { x + 1 }
        fn offloaded(path: PathBuf) { std::thread::spawn(move || std::fs::read(path)); }
        fn cheap() {
            // BLOCKING-OK: a sysfs read, answered from memory
            std::fs::read("/sys/x");
        }
        fn makes_future(path: PathBuf) -> impl Future {
            async move { std::fs::read(path) }
        }
        struct Store;
        impl Store {
            fn load(path: &Path) -> Vec<u8> { Self::read_raw(path) }
            fn read_raw(path: &Path) -> Vec<u8> { std::fs::read(path).unwrap() }
            fn stored(path: &Path) -> Vec<u8> { Store::read_raw(path) }
            async fn open(path: &Path) { Self::load(path); }
        }
        mod inner {
            pub fn remove(path: &Path) { std::fs::remove_file(path); }
        }
        async fn reads(path: &Path) {
            middle(path);
            self::middle(path);
            Store::load(path);
            Store::stored(path);
            inner::remove(path);
            pure(1);
            offloaded(path.into());
            cheap();
            tokio::task::spawn_blocking(move || middle(&path)).await;
            // BLOCKING-OK: tagged at the call
            middle(path);
        }
    "#;
    assert_eq!(
        found_in("src/x.rs", source),
        pairs(&[
            ("makes_future", "std::fs::read"),
            ("open", "Self::load"),
            ("reads", "middle"),
            ("reads", "self::middle"),
            ("reads", "Store::load"),
            ("reads", "Store::stored"),
            ("reads", "inner::remove"),
        ])
    );

    // A thread sleep blocks the worker as surely as a disk does: a retry
    // loop's `std::thread::sleep` once hid behind a "cgroupfs" tag.
    let sleeper = "fn nap() { std::thread::sleep(PAUSE); }\n\
                   async fn go() { nap(); std::thread::sleep(PAUSE); tokio::time::sleep(PAUSE).await; }";
    assert_eq!(
        found_in("src/x.rs", sleeper),
        pairs(&[("go", "nap"), ("go", "std::thread::sleep")])
    );

    // A tag inside a helper clears its callers, the way the CLI's context
    // read is cleared, and nothing else: a direct call beside it is still
    // flagged.
    let cli = r#"
        fn default_local() -> Client {
            // BLOCKING-OK: relish CLI: a one-shot read before any long-lived work
            let context = std::fs::read_to_string(path());
            Client::from(context)
        }
        async fn run() {
            let client = default_local();
            let manifest = std::fs::read_to_string("app.toml");
        }
    "#;
    assert_eq!(
        found_in("src/relish/x.rs", cli),
        pairs(&[("run", "std::fs::read_to_string")])
    );
}

/// The fixed point runs over the whole crate, through each file's `use`
/// items.
#[test]
fn the_rule_follows_sync_helpers_across_files() {
    let store = r#"
        pub fn load(path: &Path) -> Vec<u8> { read_raw(path) }
        fn read_raw(path: &Path) -> Vec<u8> { std::fs::read(path).unwrap() }
        pub struct Journal;
        impl Journal {
            pub fn open(path: &Path) -> Self { load(path); Journal }
        }
    "#;
    let caller = r#"
        use crate::store::{self, Journal};
        use crate::store::load as fetch;
        async fn go(path: &Path) {
            store::load(path);
            fetch(path);
            crate::store::load(path);
            Journal::open(path);
        }
    "#;
    let hits: Vec<(String, String)> = sites_in_files(&[
        ("src/store.rs".to_string(), store.to_string()),
        ("src/bun/caller.rs".to_string(), caller.to_string()),
    ])
    .into_iter()
    .map(|hit| (hit.site.function, hit.site.call))
    .collect();
    assert_eq!(
        hits,
        pairs(&[
            ("go", "store::load"),
            ("go", "fetch"),
            ("go", "crate::store::load"),
            ("go", "Journal::open"),
        ])
    );
}

/// `select!` arms and `join!` futures are code the task runs, and so are
/// other macros' arguments (#1860).
#[test]
fn the_rule_looks_inside_macro_arguments() {
    let source = r#"
        async fn turns(path: &Path) {
            tokio::select! {
                biased;
                _ = shutdown.cancelled() => { std::fs::remove_file(path); }
                Some(x) = rx.recv(), if std::fs::metadata(path).is_ok() => std::fs::write(path, x),
                bytes = tokio::fs::read(path) => {}
                else => { std::fs::read(path); }
            }
            let (a, b) = tokio::join!(tokio::fs::read(path), async { std::fs::copy(path, path) });
            let message = format!("{}", std::fs::read_to_string(path).unwrap());
            // BLOCKING-OK: the tag reaches into macros too
            eprintln!("{:?}", std::fs::read_link(path));
        }
        fn sync_select(path: &Path) {
            tokio::select! { _ = never() => { std::fs::read(path); } }
        }
    "#;
    assert_eq!(
        found_in("src/x.rs", source),
        pairs(&[
            ("turns", "std::fs::remove_file"),
            ("turns", "std::fs::metadata"),
            ("turns", "std::fs::write"),
            ("turns", "std::fs::read"),
            ("turns", "std::fs::copy"),
            ("turns", "std::fs::read_to_string"),
        ])
    );
}

/// `self.method()` resolves through the enclosing `impl`, as `Self::method()`
/// does (#1887).
#[test]
fn the_rule_follows_self_method_calls() {
    let source = r#"
        struct Store { path: PathBuf }
        impl Store {
            fn read_raw(&self) -> Vec<u8> { std::fs::read(&self.path).unwrap() }
            fn load(&self) -> Vec<u8> { self.read_raw() }
            fn pure(&self) -> u32 { 1 }
            async fn fetch(&self) -> u32 { 2 }
            async fn open(&self) {
                self.load();
                self.pure();
                self.fetch().await;
                tokio::task::spawn_blocking(move || store.load()).await;
            }
        }
    "#;
    assert_eq!(
        found_in("src/x.rs", source),
        pairs(&[("open", "self.load()")])
    );
}

/// A file that brings its type in with `use super::*` names the same
/// `impl` the defining file does, so a `Self::` call between the split
/// impls of one type is followed (#1887).
#[test]
fn the_rule_follows_calls_between_split_impls() {
    let agent = r#"
        pub struct BunAgent;
        impl BunAgent {
            fn read_raw(&self) -> Vec<u8> { std::fs::read("x").unwrap() }
        }
    "#;
    let launch = r#"
        use super::*;
        impl BunAgent {
            async fn go(&self) {
                Self::read_raw(self);
                self.read_raw();
            }
        }
    "#;
    let hits: Vec<(String, String)> = sites_in_files(&[
        ("src/bun/agent.rs".to_string(), agent.to_string()),
        ("src/bun/agent/launch.rs".to_string(), launch.to_string()),
    ])
    .into_iter()
    .map(|hit| (hit.site.function, hit.site.call))
    .collect();
    assert_eq!(
        hits,
        pairs(&[("go", "Self::read_raw"), ("go", "self.read_raw()")])
    );
}

/// A `select!` arm whose body has a turbofish comma, and a macro with one
/// argument that isn't an expression, used to hide every call in them
/// (#1887).
#[test]
fn the_rule_reads_select_arms_and_macro_arguments_that_partly_parse() {
    let source = r#"
        async fn turns(path: &Path) {
            tokio::select! {
                _ = first() => Ok::<(), Error>(()),
                _ = second() => { std::fs::remove_file(path); }
            }
            let empty = matches!(std::fs::read(path), Ok(v) if v.is_empty());
        }
    "#;
    assert_eq!(
        found_in("src/x.rs", source),
        pairs(&[
            ("turns", "std::fs::remove_file"),
            ("turns", "std::fs::read"),
        ])
    );
}

/// A synchronous read on a handle the async code already holds blocks the
/// worker as surely as `std::fs::read`, and a file handle opened in async
/// code is closed wherever it's dropped: on the worker, where the last
/// close of an unlinked file waits for the ext4 journal (#2565).
#[test]
fn the_rule_flags_handle_reads_and_files_closed_on_the_worker() {
    let source = r#"
        use std::io::Read;
        use tokio::fs::File;
        async fn handles(path: &Path, file: &mut std::fs::File, reader: &mut BufReader<std::fs::File>) {
            file.read_to_end(&mut bytes);
            reader.read_line(&mut line);
            file.read(&mut buffer);
            file.read_exact(&mut buffer);
            std::io::copy(&mut file, &mut out);
            std::io::read_to_string(&mut file);
            let guard = lock.read();
            let guard = shared.read().await;
            stream.read(&mut buffer).await;
            stream.read_to_end(&mut bytes).await;
            let opened = File::open(path).await;
            let created = tokio::fs::File::create(path).await?;
            let appended = tokio::fs::OpenOptions::new().append(true).open(path).await;
            let wrapped = tokio::fs::File::from_std(std_file);
            // BLOCKING-OK: the file lives in a directory nothing prunes
            let kept = File::open(path).await;
            tokio::task::spawn_blocking(move || file.read_to_end(&mut bytes)).await;
            let entry = crate::offload::open(path).await;
        }
        fn sync_reader(file: &mut std::fs::File) -> Vec<u8> {
            file.read_to_end(&mut v);
            v
        }
        async fn caller(file: &mut std::fs::File) {
            sync_reader(file);
        }
    "#;
    assert_eq!(
        found_in("src/x.rs", source),
        pairs(&[
            ("handles", ".read_to_end()"),
            ("handles", ".read_line()"),
            ("handles", ".read()"),
            ("handles", ".read_exact()"),
            ("handles", "std::io::copy"),
            ("handles", "std::io::read_to_string"),
            ("handles", "File::open (closed where it's dropped)"),
            (
                "handles",
                "tokio::fs::File::create (closed where it's dropped)"
            ),
            ("handles", ".open() (closed where it's dropped)"),
            (
                "handles",
                "tokio::fs::File::from_std (closed where it's dropped)"
            ),
        ])
    );

    // With only tokio's read traits in scope, a read is a future, awaited
    // wherever it's handed (a `select!`, a `timeout`).
    let tokio_only = r#"
        use tokio::io::{AsyncReadExt, AsyncBufReadExt};
        async fn relays(mut stream: TcpStream, mut child: ChildStdout) {
            let read = child.read_to_end(&mut output);
            tokio::time::timeout_at(deadline, stream.read(&mut chunk)).await;
            reader.read_until(b'\n', &mut bytes);
        }
    "#;
    assert_eq!(found_in("src/x.rs", tokio_only), pairs(&[]));
}

/// A `std::fs::File` that async code owns is closed where it's dropped,
/// on the worker, the same as a `tokio::fs::File` (#2565). Without types
/// the rule sees the ones whose type is written down: an async function's
/// parameter taken by value, a `let` with a type, and a closure handed to
/// the blocking pool that returns one, by its declared return type or
/// because its last expression opens it. A borrowed file isn't dropped
/// here, and a `DropOffRuntime` closes on the blocking pool.
#[test]
fn the_rule_flags_std_files_dropped_in_async_code() {
    let source = r#"
        use std::fs::File;
        use crate::off_runtime_drop::DropOffRuntime;
        use tokio::task::spawn_blocking;
        async fn owns(path: &Path, file: File, mut reader: BufReader<std::fs::File>, spare: Option<fs::File>) {
            let local: std::fs::File = make();
            let held: DropOffRuntime<File> = wrap();
            let borrowed: &File = &local;
            let typed = spawn_blocking(move || -> io::Result<File> {
                let file = tempfile::tempfile()?;
                Ok(file)
            })
            .await;
            let opened = tokio::task::spawn_blocking(move || std::fs::File::open(path)).await;
            let created = spawn_blocking(move || File::create(&path).map_err(Error::from)).await;
            let options = spawn_blocking(move || {
                let path = path.join("x");
                OpenOptions::new().append(true).open(path)
            })
            .await;
            let wrapped = spawn_blocking(move || File::open(path).map(DropOffRuntime::new)).await;
            let bytes = spawn_blocking(move || std::fs::read(path)).await;
            // BLOCKING-OK: a file in a directory nothing prunes, closed at exit
            let kept: File = make();
        }
        async fn borrows(file: &File, files: &[File], text: String) {}
        fn sync_owner(file: File) {}
        impl Store {
            async fn method(self, file: std::fs::File) {}
        }
    "#;
    let dropped = "std::fs::File (closed where it's dropped)";
    assert_eq!(
        found_in("src/x.rs", source),
        pairs(&[
            ("owns", &format!("file: {dropped}")),
            ("owns", &format!("reader: {dropped}")),
            ("owns", &format!("spare: {dropped}")),
            ("owns", &format!("local: {dropped}")),
            ("owns", &format!("spawn_blocking -> {dropped}")),
            ("owns", &format!("spawn_blocking -> {dropped}")),
            ("owns", &format!("spawn_blocking -> {dropped}")),
            ("owns", &format!("spawn_blocking -> {dropped}")),
            ("method", &format!("file: {dropped}")),
        ])
    );

    // With tokio's `File` in scope, a bare `File` is tokio's, whose opens
    // the rule already flags.
    let tokio_file = r#"
        use tokio::fs::File;
        async fn owns(file: File) {}
    "#;
    assert_eq!(found_in("src/x.rs", tokio_file), pairs(&[]));
}

/// A listening Unix socket holds its path's inode, so closing one whose
/// path was unlinked frees that inode, the way closing an unlinked file
/// does, and on ext4 it waits for the journal (#2924). A tokio
/// `UnixListener` that async code makes (`bind`, `from_std`) closes where
/// it's dropped, on the worker. A std `bind` in async code creates the
/// inode there too. A listener wrapped in `DropOffRuntime` at once is
/// tagged instead, the way `crate::off_runtime_drop::from_std` is.
#[test]
fn the_rule_flags_unix_listeners_made_in_async_code() {
    let source = r#"
        use tokio::net::UnixListener;
        async fn listens(path: &Path, std_listener: std::os::unix::net::UnixListener) {
            let bound = UnixListener::bind(path)?;
            let converted = tokio::net::UnixListener::from_std(std_listener)?;
            let inline = std::os::unix::net::UnixListener::bind(path)?;
            let pooled = tokio::task::spawn_blocking(move || std::os::unix::net::UnixListener::bind(&path)).await;
            // BLOCKING-OK: wrapped at once, so the close runs on the blocking pool
            let kept = DropOffRuntime::new(UnixListener::from_std(other)?);
        }
        fn registers(path: &Path) {
            let bound = UnixListener::bind(path);
        }
    "#;
    assert_eq!(
        found_in("src/x.rs", source),
        pairs(&[
            ("listens", "UnixListener::bind (closed where it's dropped)"),
            (
                "listens",
                "tokio::net::UnixListener::from_std (closed where it's dropped)"
            ),
            ("listens", "std::os::unix::net::UnixListener::bind"),
        ])
    );
}

/// The same holds wherever an async body takes a file by value: a trait's
/// default `async fn` and an `async` closure's parameter. And a file the
/// body hands to a closure on the blocking pool closes there, not on the
/// worker, so it isn't a hit (#2565 review).
#[test]
fn the_rule_follows_owned_files_into_traits_closures_and_the_pool() {
    let source = r#"
        use std::fs::File;
        use tokio::task::spawn_blocking;
        trait Sink {
            async fn take(&self, file: File) {}
            async fn declared(&self, file: File);
            fn sync_default(&self, file: File) {}
        }
        async fn closures() {
            let handler = async |file: File| {};
            let borrowed = async |file: &File| {};
            let sync = |file: File| {};
        }
        async fn hands_off(file: File, other: File) {
            spawn_blocking(move || drop(file)).await;
        }
        async fn closes_on_the_pool(file: File) {
            tokio::task::spawn_blocking(move || {
                file.sync_all()?;
                Ok(())
            })
            .await;
        }
        async fn only_borrows_it_inline(file: File) {
            let length = (|| file.metadata())();
        }
    "#;
    let dropped = "std::fs::File (closed where it's dropped)";
    assert_eq!(
        found_in("src/x.rs", source),
        pairs(&[
            ("take", &format!("file: {dropped}")),
            ("closures", &format!("file: {dropped}")),
            ("hands_off", &format!("other: {dropped}")),
            ("only_borrows_it_inline", &format!("file: {dropped}")),
        ])
    );
}

#[test]
fn the_rule_flags_prints_in_buns_async_code_but_not_relishs() {
    let source = r#"
        fn report(error: &str) { eprintln!("bun: {error}"); }
        fn queued(error: &str) { crate::diag!("bun: {error}"); }
        async fn turn(error: &str) {
            eprintln!("bun: {error}");
            println!("bun: ready");
            eprint!("bun: ");
            print!("{}", format!("{error}"));
            report(error);
            queued(error);
            crate::diag!("bun: {error}");
            crate::diag_stdout!("bun: ready");
            tokio::task::spawn_blocking(move || eprintln!("off the runtime")).await;
            // BLOCKING-OK: a test hook, just before the process exits
            eprintln!("bun: exiting");
        }
    "#;
    assert_eq!(
        found_in("src/bun/x.rs", source),
        pairs(&[
            ("turn", "eprintln!"),
            ("turn", "println!"),
            ("turn", "eprint!"),
            ("turn", "print!"),
            ("turn", "report"),
        ])
    );
    assert_eq!(found_in("src/relish/x.rs", source), pairs(&[]));
    assert_eq!(found_in("src/bin/relish.rs", source), pairs(&[]));
}
