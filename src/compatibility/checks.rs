//! A check that no new equality test on a format number appears outside
//! this module (#3404).
//!
//! Two releases can only run side by side if nothing asks the other side
//! for *the same* number. So a comparison of format numbers belongs in one
//! place, [`super::level`], which compares ranges. The issue's finish line
//! is "`rg` finds no equality check on formats outside the module that owns
//! them". This test is that `rg`, run on every build, so the line can't be
//! crossed backwards by a change nobody searched.
//!
//! It parses `src/` with `syn`, as `formats` and `blocking_rule` do, and
//! counts, outside test code:
//!
//! - `==` and `!=` where one side names a format number: the pair
//!   (`CURRENT`), a constant whose name holds `SCHEMA`, `VERSION` or
//!   `FORMAT`, a `schema`, `schema_version` or `state_format` field, or a
//!   `version` or `format` field compared with a constant or a literal;
//! - calls to `require_current`, which is the pair's equality by name;
//! - a `strip_prefix` of `report_header()`, which is how a report frame's
//!   header is compared;
//! - a `match` arm whose pattern is such a constant.
//!
//! Every site that exists today is in [`KNOWN`], with whom it concerns. A
//! new one fails the test until somebody has looked: should it compare
//! levels through [`super::level`] instead? And a listed one that's gone
//! fails too, so the list shrinks as the checks move over.
//!
//! What it can't see: a strict decode that fails on a shape it doesn't
//! know, which the fixtures of #3408 catch; and two pairs compared under
//! names that say nothing, as `format_jump` in `src/upgrade/compatibility.rs`
//! does (`running != target`) for `relish upgrade` and the OS image checks.
//! Those stop compiling when the pair's type goes, which is how they're
//! found.

use std::collections::BTreeMap;
use std::path::Path;

use syn::visit::Visit;

use crate::blocking_rule::source_files;
use crate::formats::is_test_only;
use crate::macro_args::{MacroArgs, macro_args};

/// Whom a known check concerns, which says what happens to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Concerns {
    /// Compares the `protocol` and `state` pair. #3404 replaces each with
    /// a rule from [`super::level`] and removes the row.
    Pair,
    /// Another running node wrote the number. Has to go before 1.0. No
    /// row holds it now that a capability report is read by "anything that
    /// decodes, from the oldest readable schema up"; it stays so a new
    /// check of this kind has a name to be listed under, and counts.
    #[allow(dead_code)]
    Peers,
    /// The number is in replicated council state. Has to go before 1.0. No
    /// row holds it now that apply no longer compares a test lease's
    /// number; like `Peers`, it stays so a new one has a name and counts.
    #[allow(dead_code)]
    Replicated,
    /// One node's own file, read only by that node's later binaries. It
    /// learns to read the previous schema too (the upgrade plan's U5).
    OwnFiles,
    /// A file kept across releases on purpose: an archive, a backup.
    CrossesReleases,
    /// A file the release tooling writes and a node or `relish` reads.
    ReleaseFiles,
    /// Not one of our cluster formats: somebody else's protocol, or a
    /// tool's own file.
    NotAClusterFormat,
}

/// One file's known checks.
#[derive(Debug, Clone, Copy)]
struct Known {
    /// The file, from the crate's root.
    file: &'static str,
    /// How many checks it has outside its test code.
    checks: usize,
    /// Whom they concern.
    concerns: Concerns,
}

const fn known(file: &'static str, checks: usize, concerns: Concerns) -> Known {
    Known {
        file,
        checks,
        concerns,
    }
}

/// Every equality check on a format number outside this module. Remove a
/// row when its checks move to [`super::level`]; never add one without
/// asking whether the new check should be there instead.
const KNOWN: &[Known] = &[
    // The pair, by channel: #3404 moves each to `level` and removes its row.
    known("src/bun/api/internal.rs", 3, Concerns::Pair),
    known("src/bun/api/join.rs", 1, Concerns::Pair),
    known("src/bun/api/registry.rs", 2, Concerns::Pair),
    known("src/bun/job_store.rs", 1, Concerns::Pair),
    known("src/council/backup.rs", 1, Concerns::Pair),
    known("src/council/network.rs", 2, Concerns::Pair),
    known("src/council/state_machine.rs", 1, Concerns::Pair),
    known("src/mustard/message.rs", 2, Concerns::Pair),
    known("src/mustard/protocol.rs", 2, Concerns::Pair),
    known("src/reporting/transport.rs", 1, Concerns::Pair),
    known("src/sesame/join.rs", 3, Concerns::Pair),
    known("src/sesame/renewal.rs", 2, Concerns::Pair),
    known("src/sesame/security_view.rs", 1, Concerns::Pair),
    known("src/upgrade/compatibility.rs", 1, Concerns::Pair),
    // Node records with their own schema numbers.
    known("src/appliance/seed.rs", 1, Concerns::OwnFiles),
    known("src/bun/discovery_owners.rs", 1, Concerns::OwnFiles),
    known("src/bun/egress_owners.rs", 1, Concerns::OwnFiles),
    known("src/cluster/applied.rs", 1, Concerns::OwnFiles),
    known("src/grill/mixed.rs", 1, Concerns::OwnFiles),
    known("src/grill/network_leases.rs", 2, Concerns::OwnFiles),
    known("src/grill/process_owner.rs", 1, Concerns::OwnFiles),
    known("src/grill/records.rs", 2, Concerns::OwnFiles),
    known("src/grill/runc_intent.rs", 1, Concerns::OwnFiles),
    known("src/grill/snapshot.rs", 1, Concerns::OwnFiles),
    known("src/grill/volume/owned.rs", 1, Concerns::OwnFiles),
    known("src/moves/fence.rs", 1, Concerns::OwnFiles),
    known("src/moves/tombstones.rs", 1, Concerns::OwnFiles),
    known("src/onion/kernel_owners.rs", 1, Concerns::OwnFiles),
    known("src/sesame/identity_store.rs", 1, Concerns::OwnFiles),
    // The standalone node's lease store. The state machine used to make
    // this comparison too, when it applied an entry; now only the file does.
    known("src/testkit/lease.rs", 1, Concerns::OwnFiles),
    // Archives, the root CA backup and the cluster export.
    known(
        "src/grill/archive/manifest.rs",
        1,
        Concerns::CrossesReleases,
    ),
    known("src/grill/archive/seal.rs", 1, Concerns::CrossesReleases),
    known("src/relish/cluster_export.rs", 1, Concerns::CrossesReleases),
    known("src/sesame/root_backup.rs", 1, Concerns::CrossesReleases),
    // The quickstart's guest image metadata. The second count is the Lima
    // version, which is no format. The OS channel file and the release
    // metadata were here too, until they learnt to read a later schema.
    known(
        "src/relish/quickstart/artifacts.rs",
        2,
        Concerns::ReleaseFiles,
    ),
    // OCI manifests, EDNS, the secret provider protocol, and tools' own files.
    known("src/grill/oci_pull.rs", 1, Concerns::NotAClusterFormat),
    known("src/onion/dns.rs", 1, Concerns::NotAClusterFormat),
    known(
        "src/relish/agent/patch/workspace.rs",
        1,
        Concerns::NotAClusterFormat,
    ),
    known("src/relish/bench_jobs.rs", 1, Concerns::NotAClusterFormat),
    known("src/relish/gym/score.rs", 1, Concerns::NotAClusterFormat),
    known(
        "src/relish/local_context.rs",
        1,
        Concerns::NotAClusterFormat,
    ),
    known(
        "src/relish/mcp/credentials.rs",
        1,
        Concerns::NotAClusterFormat,
    ),
    known(
        "src/relish/quickstart/state.rs",
        1,
        Concerns::NotAClusterFormat,
    ),
    known(
        "src/sesame/secret_provider.rs",
        1,
        Concerns::NotAClusterFormat,
    ),
    known(
        "src/testkit/bench/compare.rs",
        1,
        Concerns::NotAClusterFormat,
    ),
];

/// Whether `name` is a constant that holds a format number, by its name.
fn is_format_constant(name: &str) -> bool {
    let shouts = name.len() > 1
        && name
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_');
    shouts
        && (name == "CURRENT"
            || name.contains("SCHEMA")
            || name.contains("VERSION")
            || name.contains("FORMAT"))
}

/// What one side of a comparison names.
#[derive(Default)]
struct Side {
    /// A format constant, or a field that only ever holds a format number.
    names_a_format: bool,
    /// A `version` or `format` field, which may hold anything.
    names_a_loose_field: bool,
    /// An integer literal.
    has_a_number: bool,
}

impl<'ast> Visit<'ast> for Side {
    fn visit_ident(&mut self, ident: &'ast syn::Ident) {
        let name = ident.to_string();
        if is_format_constant(&name)
            || matches!(name.as_str(), "schema" | "schema_version" | "state_format")
        {
            self.names_a_format = true;
        }
        if matches!(name.as_str(), "version" | "format") {
            self.names_a_loose_field = true;
        }
    }

    fn visit_lit_int(&mut self, _: &'ast syn::LitInt) {
        self.has_a_number = true;
    }
}

fn side(expression: &syn::Expr) -> Side {
    let mut side = Side::default();
    side.visit_expr(expression);
    side
}

/// Counts the equality checks on format numbers in one file, outside its
/// test code.
#[derive(Default)]
struct Checks {
    count: usize,
}

impl<'ast> Visit<'ast> for Checks {
    fn visit_item_mod(&mut self, node: &'ast syn::ItemMod) {
        if !is_test_only(&node.attrs) {
            syn::visit::visit_item_mod(self, node);
        }
    }

    fn visit_item_fn(&mut self, node: &'ast syn::ItemFn) {
        if !is_test_only(&node.attrs) {
            syn::visit::visit_item_fn(self, node);
        }
    }

    fn visit_item_impl(&mut self, node: &'ast syn::ItemImpl) {
        if !is_test_only(&node.attrs) {
            syn::visit::visit_item_impl(self, node);
        }
    }

    fn visit_impl_item_fn(&mut self, node: &'ast syn::ImplItemFn) {
        if !is_test_only(&node.attrs) {
            syn::visit::visit_impl_item_fn(self, node);
        }
    }

    fn visit_expr_binary(&mut self, node: &'ast syn::ExprBinary) {
        if matches!(node.op, syn::BinOp::Eq(_) | syn::BinOp::Ne(_)) {
            let (left, right) = (side(&node.left), side(&node.right));
            let loose = |field: &Side, other: &Side| {
                field.names_a_loose_field && (other.has_a_number || other.names_a_format)
            };
            if left.names_a_format
                || right.names_a_format
                || loose(&left, &right)
                || loose(&right, &left)
            {
                self.count += 1;
            }
        }
        syn::visit::visit_expr_binary(self, node);
    }

    fn visit_expr_method_call(&mut self, node: &'ast syn::ExprMethodCall) {
        let method = node.method.to_string();
        let compares_a_header = method == "strip_prefix"
            && node.args.iter().any(|argument| {
                let mut names = Names::default();
                names.visit_expr(argument);
                names.0.iter().any(|name| name == "report_header")
            });
        if method == "require_current" || compares_a_header {
            self.count += 1;
        }
        syn::visit::visit_expr_method_call(self, node);
    }

    fn visit_arm(&mut self, node: &'ast syn::Arm) {
        let mut names = Names::default();
        names.visit_pat(&node.pat);
        if names.0.iter().any(|name| is_format_constant(name)) {
            self.count += 1;
        }
        syn::visit::visit_arm(self, node);
    }

    // `syn` leaves a macro's arguments as tokens, so a check inside
    // `matches!` or `select!` needs them parsed first.
    fn visit_macro(&mut self, node: &'ast syn::Macro) {
        match macro_args(node) {
            MacroArgs::Select(arms) => {
                for arm in &arms {
                    for expression in arm.future.iter().chain(&arm.condition) {
                        self.visit_expr(expression);
                    }
                    self.visit_expr(&arm.body);
                }
            }
            MacroArgs::Join(expressions) | MacroArgs::Other(expressions) => {
                for expression in &expressions {
                    self.visit_expr(expression);
                }
            }
        }
    }
}

/// Every identifier in what it visits.
#[derive(Default)]
struct Names(Vec<String>);

impl<'ast> Visit<'ast> for Names {
    fn visit_ident(&mut self, ident: &'ast syn::Ident) {
        self.0.push(ident.to_string());
    }
}

/// How many equality checks on format numbers `source` has outside its
/// test code.
fn equality_checks(source: &str) -> usize {
    let file = syn::parse_file(source).expect("the source parses");
    let mut checks = Checks::default();
    checks.visit_file(&file);
    checks.count
}

/// What's wrong with `known` for these files, each given as its path and
/// its number of checks. Empty when the list is right.
fn problems(known: &[Known], found: &BTreeMap<String, usize>) -> Vec<String> {
    let mut problems = Vec::new();
    let mut listed: BTreeMap<&str, usize> = BTreeMap::new();
    for entry in known {
        if listed.insert(entry.file, entry.checks).is_some() {
            problems.push(format!("{} is listed twice", entry.file));
        }
    }
    for (file, &checks) in found {
        match listed.get(file.as_str()) {
            None => problems.push(format!(
                "{file} has {checks} equality check(s) on a format number and isn't listed: \
                 compare levels through src/compatibility/level.rs, or list it with whom it concerns"
            )),
            Some(&expected) if checks > expected => problems.push(format!(
                "{file} has {checks} equality checks on a format number, and the list says \
                 {expected}: compare levels through src/compatibility/level.rs, or raise the count"
            )),
            Some(&expected) if checks < expected => problems.push(format!(
                "{file} has {checks} equality checks on a format number, and the list says \
                 {expected}: lower the count"
            )),
            Some(_) => {}
        }
    }
    for file in listed.keys() {
        if !found.contains_key(*file) {
            problems.push(format!(
                "{file} is listed and has no equality check on a format number left: remove its row"
            ));
        }
    }
    problems
}

/// The module that owns format comparisons, which the rule leaves alone.
fn is_owning_module(file: &str) -> bool {
    file == "src/compatibility.rs" || file.starts_with("src/compatibility/")
}

fn crate_checks() -> BTreeMap<String, usize> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    source_files(root)
        .into_iter()
        .filter_map(|file| {
            let relative = file.strip_prefix(root).unwrap().display().to_string();
            if is_owning_module(&relative) {
                return None;
            }
            let checks = equality_checks(&std::fs::read_to_string(&file).unwrap());
            (checks > 0).then_some((relative, checks))
        })
        .collect()
}

#[test]
fn no_new_equality_check_on_a_format_number_outside_this_module() {
    let problems = problems(KNOWN, &crate_checks());
    assert!(
        problems.is_empty(),
        "the list in src/compatibility/checks.rs doesn't match the code:\n{}",
        problems.join("\n")
    );
}

/// The checks that have to be gone before 1.0.0 are the ones another node
/// can trip over. This keeps their number in view: it only goes down.
#[test]
fn the_checks_that_must_go_before_1_0_are_counted() {
    let must_go: usize = KNOWN
        .iter()
        .filter(|entry| {
            matches!(
                entry.concerns,
                Concerns::Pair | Concerns::Peers | Concerns::Replicated
            )
        })
        .map(|entry| entry.checks)
        .sum();
    assert_eq!(must_go, MUST_GO_BEFORE_1_0, "lower MUST_GO_BEFORE_1_0");
}

/// How many listed checks concern the pair, peers or replicated state.
const MUST_GO_BEFORE_1_0: usize = 23;

#[test]
fn a_comparison_with_the_pair_or_a_format_constant_is_counted() {
    assert_eq!(
        equality_checks("fn f(a: Compatibility) -> bool { a == crate::compatibility::CURRENT }"),
        1
    );
    assert_eq!(
        equality_checks("fn f(m: &Message) -> bool { m.state_format != CURRENT.state }"),
        1
    );
    assert_eq!(
        equality_checks("fn f(r: &Record) -> bool { r.schema != SCHEMA }"),
        1
    );
    assert_eq!(
        equality_checks("fn f(b: &[u8]) -> bool { b.first() != Some(&GossipMessage::VERSION) }"),
        1
    );
    assert_eq!(
        equality_checks("fn f(fixed: [u8; 9]) -> bool { fixed[8] != SEAL_VERSION }"),
        1
    );
}

#[test]
fn a_version_or_format_field_counts_only_against_a_number() {
    assert_eq!(
        equality_checks("fn f(j: &Journal) -> bool { j.version != 1 }"),
        1
    );
    assert_eq!(
        equality_checks("fn f(b: &Backup) -> bool { b.format == BACKUP_FORMAT }"),
        1
    );
    // Two releases' versions, or an enum named like one: not a format number.
    assert_eq!(
        equality_checks("fn f(a: &Node, b: &Node) -> bool { a.version == b.version }"),
        0
    );
    assert_eq!(
        equality_checks("fn f(s: &Slot) -> bool { s.format == SlotFormat::Final }"),
        0
    );
    assert_eq!(
        equality_checks("fn f(a: u32, b: u32) -> bool { a == b }"),
        0
    );
}

#[test]
fn the_pair_s_equality_by_name_and_a_header_prefix_are_counted() {
    assert_eq!(
        equality_checks("fn f(r: Request) -> bool { r.compatibility.require_current().is_ok() }"),
        1
    );
    assert_eq!(
        equality_checks("fn f(p: &[u8]) -> Option<&[u8]> { p.strip_prefix(&report_header()) }"),
        1
    );
    assert_eq!(
        equality_checks("fn f(p: &str) -> Option<&str> { p.strip_prefix(\"v\") }"),
        0
    );
}

#[test]
fn a_match_arm_on_a_format_constant_is_counted() {
    let source = "fn f(schema: u32) -> bool {
        match schema {
            MANIFEST_SCHEMA => true,
            Some(SNAPSHOT_FORMAT_VERSION) => true,
            other => false,
        }
    }";
    assert_eq!(equality_checks(source), 2);
}

#[test]
fn test_code_is_skipped_and_macros_are_read() {
    let source = "
        fn f(r: &Record) -> bool { matches!(r, Record { .. }) && !(r.schema != SCHEMA) }
        #[cfg(test)]
        mod tests {
            #[test]
            fn t() { assert!(record.schema == SCHEMA); }
        }
        #[cfg(any(test, feature = \"fuzzing\"))]
        fn shipped_with_the_feature(r: &Record) -> bool { r.schema == SCHEMA }
        fn in_a_macro(r: &Record) { debug_assert!(r.schema == SCHEMA); }
    ";
    assert_eq!(equality_checks(source), 3);
}

fn found(files: &[(&str, usize)]) -> BTreeMap<String, usize> {
    files
        .iter()
        .map(|(file, checks)| (file.to_string(), *checks))
        .collect()
}

#[test]
fn a_new_check_fails_until_it_is_listed() {
    let list = [known("src/a.rs", 1, Concerns::OwnFiles)];
    assert!(problems(&list, &found(&[("src/a.rs", 1)])).is_empty());

    let unlisted = problems(&list, &found(&[("src/a.rs", 1), ("src/b.rs", 2)]));
    assert_eq!(unlisted.len(), 1, "{unlisted:?}");
    assert!(unlisted[0].starts_with("src/b.rs has 2 equality check(s)"));
    assert!(unlisted[0].contains("src/compatibility/level.rs"));

    let grown = problems(&list, &found(&[("src/a.rs", 2)]));
    assert_eq!(grown.len(), 1, "{grown:?}");
    assert!(grown[0].contains("the list says 1"), "{grown:?}");
}

#[test]
fn a_check_that_is_gone_has_to_leave_the_list() {
    let list = [
        known("src/a.rs", 2, Concerns::Pair),
        known("src/b.rs", 1, Concerns::Pair),
    ];
    let shrunk = problems(&list, &found(&[("src/a.rs", 1)]));
    assert_eq!(shrunk.len(), 2, "{shrunk:?}");
    assert!(shrunk[0].ends_with("lower the count"), "{shrunk:?}");
    assert!(shrunk[1].ends_with("remove its row"), "{shrunk:?}");
}

#[test]
fn a_file_listed_twice_is_reported() {
    let list = [
        known("src/a.rs", 1, Concerns::Pair),
        known("src/a.rs", 1, Concerns::OwnFiles),
    ];
    let twice = problems(&list, &found(&[("src/a.rs", 1)]));
    assert_eq!(twice, ["src/a.rs is listed twice"]);
}

#[test]
fn the_owning_module_is_left_alone() {
    assert!(is_owning_module("src/compatibility.rs"));
    assert!(is_owning_module("src/compatibility/level.rs"));
    assert!(!is_owning_module("src/upgrade/compatibility.rs"));
}
