//! API answers `relish` decodes never decode into a replicated type
//! (#3434), checked mechanically.
//!
//! [`crate::replicated`] makes every type the council replicates refuse a
//! field it doesn't know. That's right for a log entry and wrong for an API
//! answer: an older `relish` that reads an answer into such a type fails
//! the day the server adds a field to it. The rule is that answers have
//! types of their own, which ignore what they don't know.
//!
//! The check finds the types `relish` decodes answers into, walks their
//! fields the way the replicated walk does, and fails when it reaches a
//! type the replicated walk also reaches and holds to the attribute.
//! Today's overlaps are in [`EXCEPTIONS`], each with an answer that carries
//! it; #3434 removes them. A new overlap fails, and so does a row that no
//! longer overlaps, so the list only shrinks.
//!
//! Where the roots come from, all outside test code:
//!
//! - in `src/relish/client.rs`, the success type of every `async fn` that
//!   returns a `Result`: the client's methods return what they decoded;
//! - anywhere under `src/relish/`, the type written in a decoding call:
//!   `.json::<T>()`, `serde_json::from_slice::<T>(..)` and its siblings,
//!   and the client's own typed helpers;
//! - anywhere under `src/relish/`, the type of a `let` whose value comes
//!   from such a call: `let nodes: Vec<NodeStatus> = response.json()...`.
//!
//! A struct defined inside a function body, as the client does for a
//! one-off answer, has no name outside it, so its fields are roots in its
//! place.
//!
//! What it can't see: an answer read as `serde_json::Value` and picked
//! apart by hand; a decode whose type is only inferred, outside
//! `client.rs`; a decode inside a macro's arguments; and readers that
//! aren't `relish` at all (the dashboard's JavaScript, another node, an
//! outside controller). It also takes a file `relish` reads from disk with
//! `serde_json` for an answer, which errs on the strict side.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use syn::visit::Visit;

use crate::replicated::{Definition, crate_sources, crate_walk, definitions, names_in};

/// The methods and the client's helpers whose type argument is what an
/// answer decodes into.
const DECODERS: &[&str] = &[
    "json",
    "get_typed_json",
    "parse_typed_response",
    "json_or_api_error",
];

/// The `serde_json` functions that decode. `toml::from_str` reads a file a
/// person wrote, never an answer, so only `serde_json::` paths count.
const JSON_FUNCTIONS: &[&str] = &["from_slice", "from_str", "from_value", "from_reader"];

/// Whether `path` is one of [`DECODERS`], or `serde_json::` and one of
/// [`JSON_FUNCTIONS`].
fn is_decoder(path: &syn::Path) -> bool {
    let mut segments = path.segments.iter().rev();
    let Some(last) = segments.next() else {
        return false;
    };
    let name = last.ident.to_string();
    DECODERS.contains(&name.as_str())
        || JSON_FUNCTIONS.contains(&name.as_str())
            && segments
                .next()
                .is_some_and(|krate| krate.ident == "serde_json")
}

/// The client's own file, where a method's return type is what it decoded.
const CLIENT: &str = "src/relish/client.rs";

/// Collects one file's roots: each type name, with where it was found.
struct Roots<'a> {
    file: &'a str,
    /// The function being read, for the message.
    function: String,
    found: BTreeMap<String, String>,
    /// Structs defined inside a function body: their names mean nothing
    /// outside it, so their fields are the roots.
    local: BTreeSet<String>,
}

impl Roots<'_> {
    fn add(&mut self, names: BTreeSet<String>) {
        let place = format!("{} ({})", self.function, self.file);
        for name in names {
            self.found.entry(name).or_insert_with(|| place.clone());
        }
    }

    /// The success type of a `Result` return type.
    fn returned(&mut self, signature: &syn::Signature) {
        if self.file != CLIENT || signature.asyncness.is_none() {
            return;
        }
        let syn::ReturnType::Type(_, ty) = &signature.output else {
            return;
        };
        let syn::Type::Path(path) = &**ty else {
            return;
        };
        let Some(last) = path.path.segments.last() else {
            return;
        };
        if last.ident != "Result" {
            return;
        }
        if let syn::PathArguments::AngleBracketed(arguments) = &last.arguments
            && let Some(syn::GenericArgument::Type(success)) = arguments.args.first()
        {
            self.add(names_in(success));
        }
    }

    fn type_arguments(&mut self, arguments: &syn::AngleBracketedGenericArguments) {
        for argument in &arguments.args {
            if let syn::GenericArgument::Type(ty) = argument {
                self.add(names_in(ty));
            }
        }
    }

    fn function(&mut self, name: &syn::Ident, attrs: &[syn::Attribute]) -> Option<String> {
        if crate::formats::is_test_only(attrs) {
            return None;
        }
        Some(std::mem::replace(&mut self.function, name.to_string()))
    }
}

/// Whether `expression` decodes JSON anywhere inside it.
fn decodes(expression: &syn::Expr) -> bool {
    struct Finder(bool);
    impl<'ast> Visit<'ast> for Finder {
        fn visit_expr_method_call(&mut self, node: &'ast syn::ExprMethodCall) {
            self.0 |= DECODERS.contains(&node.method.to_string().as_str());
            syn::visit::visit_expr_method_call(self, node);
        }
        fn visit_expr_path(&mut self, node: &'ast syn::ExprPath) {
            self.0 |= is_decoder(&node.path);
        }
    }
    let mut finder = Finder(false);
    finder.visit_expr(expression);
    finder.0
}

impl<'ast> Visit<'ast> for Roots<'_> {
    fn visit_item_mod(&mut self, node: &'ast syn::ItemMod) {
        if !crate::formats::is_test_only(&node.attrs) {
            syn::visit::visit_item_mod(self, node);
        }
    }

    fn visit_item_fn(&mut self, node: &'ast syn::ItemFn) {
        if let Some(outer) = self.function(&node.sig.ident, &node.attrs) {
            self.returned(&node.sig);
            syn::visit::visit_item_fn(self, node);
            self.function = outer;
        }
    }

    fn visit_impl_item_fn(&mut self, node: &'ast syn::ImplItemFn) {
        if let Some(outer) = self.function(&node.sig.ident, &node.attrs) {
            self.returned(&node.sig);
            syn::visit::visit_impl_item_fn(self, node);
            self.function = outer;
        }
    }

    fn visit_item_struct(&mut self, node: &'ast syn::ItemStruct) {
        if !self.function.is_empty() {
            self.local.insert(node.ident.to_string());
            for field in &node.fields {
                self.add(names_in(&field.ty));
            }
        }
    }

    fn visit_expr_method_call(&mut self, node: &'ast syn::ExprMethodCall) {
        if DECODERS.contains(&node.method.to_string().as_str())
            && let Some(turbofish) = &node.turbofish
        {
            self.type_arguments(turbofish);
        }
        syn::visit::visit_expr_method_call(self, node);
    }

    fn visit_expr_call(&mut self, node: &'ast syn::ExprCall) {
        if let syn::Expr::Path(function) = &*node.func
            && is_decoder(&function.path)
            && let Some(last) = function.path.segments.last()
            && let syn::PathArguments::AngleBracketed(arguments) = &last.arguments
        {
            self.type_arguments(arguments);
        }
        syn::visit::visit_expr_call(self, node);
    }

    fn visit_local(&mut self, node: &'ast syn::Local) {
        if let syn::Pat::Type(typed) = &node.pat
            && let Some(init) = &node.init
            && decodes(&init.expr)
        {
            self.add(names_in(&typed.ty));
        }
        syn::visit::visit_local(self, node);
    }
}

/// Every type name `relish` decodes an answer into, with where: a function
/// and its file. `sources` is every file's path and text; only those under
/// `src/relish/` are read. A function in `not_answers` reads a file, not an
/// answer, and is left out; the second value names the rows of it that
/// match nothing.
pub(crate) fn roots(
    sources: &[(String, String)],
    not_answers: &[(&str, &str, &str)],
) -> (BTreeMap<String, String>, Vec<String>) {
    let mut found = BTreeMap::new();
    let mut used = BTreeSet::new();
    // The client first, so a type it returns is recorded as its answer and
    // not as whatever else decodes it.
    let mut ordered: Vec<&(String, String)> = sources.iter().collect();
    ordered.sort_by_key(|(file, _)| file != CLIENT);
    for (file, text) in ordered {
        if !file.starts_with("src/relish/") {
            continue;
        }
        let parsed = syn::parse_file(text).unwrap_or_else(|error| panic!("{file}: {error}"));
        let mut roots = Roots {
            file,
            function: String::new(),
            found: BTreeMap::new(),
            local: BTreeSet::new(),
        };
        roots.visit_file(&parsed);
        for (name, place) in roots.found {
            if let Some(row) = not_answers
                .iter()
                .find(|(function, file, _)| place == format!("{function} ({file})"))
            {
                used.insert((row.0, row.1));
            } else if !roots.local.contains(&name) {
                found.entry(name).or_insert(place);
            }
        }
    }
    let stale = not_answers
        .iter()
        .filter(|(function, file, _)| !used.contains(&(*function, *file)))
        .map(|(function, file, _)| {
            format!(
                "NOT_ANSWERS names {function} in {file}, and nothing there decodes JSON any \
                 more. Take the row out"
            )
        })
        .collect();
    (found, stale)
}

/// What the walk from the answers found.
#[derive(Debug, Default)]
pub(crate) struct Reach {
    /// Every definition reached, as `(file, name)`, with the root it was
    /// reached from and where that root is decoded.
    pub(crate) reached: BTreeMap<(String, String), String>,
    /// Names the walk couldn't place, one line each.
    pub(crate) problems: Vec<String>,
}

/// Walk `definitions` from `roots`. A name `src/` doesn't define is
/// somebody else's and is left alone. A name it defines more than once
/// means the one in the file that mentions it, or else the one `same_name`
/// gives; with neither, it's a problem.
pub(crate) fn reach(
    definitions: &[Definition],
    roots: &BTreeMap<String, String>,
    same_name: &[(&str, &str)],
) -> Reach {
    let mut by_name: BTreeMap<&str, Vec<&Definition>> = BTreeMap::new();
    for definition in definitions {
        by_name
            .entry(&definition.name)
            .or_default()
            .push(definition);
    }
    let mut found = Reach::default();
    let mut used_same_name = BTreeSet::new();
    // A name to look up, the file that mentions it, and the answer it
    // belongs to.
    let mut queue: VecDeque<(String, String, String)> = roots
        .iter()
        .map(|(name, place)| {
            let file = place
                .rsplit_once('(')
                .map(|(_, file)| file.trim_end_matches(')').to_string())
                .unwrap_or_default();
            (name.clone(), file, format!("{name}, decoded in {place}"))
        })
        .collect();
    let mut looked_up = BTreeSet::new();
    while let Some((name, mentioned_in, answer)) = queue.pop_front() {
        let candidates = by_name.get(name.as_str()).cloned().unwrap_or_default();
        let chosen: Vec<&Definition> = if candidates.len() <= 1 {
            candidates
        } else if let Some(local) = candidates
            .iter()
            .copied()
            .find(|candidate| candidate.file == mentioned_in)
        {
            vec![local]
        } else {
            let listed: Vec<&Definition> = candidates
                .iter()
                .copied()
                .filter(|candidate| {
                    same_name
                        .iter()
                        .any(|(same, file)| *same == name && *file == candidate.file)
                })
                .collect();
            if listed.is_empty() {
                let files: Vec<&str> = candidates
                    .iter()
                    .map(|candidate| candidate.file.as_str())
                    .collect();
                found.problems.push(format!(
                    "{name}, mentioned in {mentioned_in} ({answer}), is defined in {}: say \
                     which in SAME_NAME",
                    files.join(" and ")
                ));
            }
            for definition in &listed {
                used_same_name.insert((definition.name.as_str(), definition.file.as_str()));
            }
            listed
        };
        for definition in chosen {
            let key = (definition.file.clone(), definition.name.clone());
            if !looked_up.insert(key.clone()) {
                continue;
            }
            found.reached.insert(key, answer.clone());
            let next = if definition.decodes_as.is_empty() {
                &definition.mentions
            } else {
                &definition.decodes_as
            };
            for mentioned in next {
                queue.push_back((mentioned.clone(), definition.file.clone(), answer.clone()));
            }
        }
    }
    for (name, file) in same_name {
        if !used_same_name.contains(&(*name, *file)) {
            found.problems.push(format!(
                "SAME_NAME says {name} means the one in {file}, and the walk never had to \
                 choose it. Take the row out"
            ));
        }
    }
    found
}

/// What's wrong with `exceptions`, given what the answers reach and which
/// types the council replicates and holds to the attribute. Empty when the
/// list is exactly today's overlaps.
pub(crate) fn overlap_problems(
    reached: &BTreeMap<(String, String), String>,
    replicated: &BTreeSet<(String, String)>,
    exceptions: &[(&str, &str, &str)],
) -> Vec<String> {
    let mut problems = Vec::new();
    let mut overlapping = BTreeSet::new();
    for ((file, name), answer) in reached {
        if !replicated.contains(&(file.clone(), name.clone())) {
            continue;
        }
        overlapping.insert(name.as_str());
        if !exceptions.iter().any(|(excepted, _, _)| excepted == name) {
            problems.push(format!(
                "{name} ({file}) is replicated, so it refuses a field it doesn't know, and \
                 relish decodes an answer into it ({answer}): give the answer a type of its \
                 own"
            ));
        }
    }
    for (name, _, issue) in exceptions {
        if !overlapping.contains(name) {
            problems.push(format!(
                "{name} is in EXCEPTIONS ({issue}) and no answer relish decodes reaches it \
                 any more. Take the row out"
            ));
        }
    }
    problems
}

/// Functions under `src/relish/` that decode JSON from a file, not from an
/// answer, each with what the file is. Their types aren't roots.
const NOT_ANSWERS: &[(&str, &str, &str)] = &[
    (
        "bootstrap_join_token_expiry",
        "src/relish/bare_metal.rs",
        "`secrets/security-bootstrap.json`, the security state `relish cluster create` wrote for the first node",
    ),
    (
        "load",
        "src/relish/quickstart/security.rs",
        "the quickstart cluster's saved bootstrap credentials",
    ),
    (
        "resolve_secret_pubkey",
        "src/relish/commands.rs",
        "the security bootstrap file `relish secret` reads the public key from",
    ),
];

/// For a name `src/` defines more than once, where neither definition is
/// in the file that mentions it: the file whose definition the answer
/// means.
const SAME_NAME: &[(&str, &str)] = &[
    ("ArchiveListing", "src/ketchup/export.rs"),
    ("EventKind", "src/bun/events.rs"),
    ("NodeState", "src/mustard/state.rs"),
    ("NodeStatus", "src/bun/agent/status.rs"),
    ("PolicyAction", "src/config/policy.rs"),
    ("ScheduleError", "src/meat/scheduler.rs"),
    ("Transfer", "src/moves/types.rs"),
    ("Verdict", "src/policy/mod.rs"),
];

/// Replicated types that an answer `relish` decodes still reaches: the
/// type, one answer that carries it with where `relish` decodes that
/// answer, and the issue that gives the answer a type of its own. Seeded
/// with every overlap there was when the check was written. A row for a
/// type no answer reaches any more fails the test, so the list only
/// shrinks.
const EXCEPTIONS: &[(&str, &str, &str)] = &[
    (
        "AcmeHostStatus",
        "AcmeStatus, decoded in acme_status (src/relish/client.rs)",
        "#3434",
    ),
    (
        "AddressConflict",
        "AddressListing, decoded in addresses (src/relish/client.rs)",
        "#3434",
    ),
    (
        "AddressMove",
        "AddressListing, decoded in addresses (src/relish/client.rs)",
        "#3434",
    ),
    (
        "AddressSpec",
        "ClusterExport, decoded in cluster_export (src/relish/client.rs)",
        "#3434",
    ),
    (
        "AppId",
        "Assessment, decoded in resilience (src/relish/client.rs)",
        "#3434",
    ),
    (
        "AppSpec",
        "AppSpecView, decoded in app_spec (src/relish/client.rs)",
        "#3434",
    ),
    (
        "AutoscaleSpec",
        "AppSpecView, decoded in app_spec (src/relish/client.rs)",
        "#3434",
    ),
    (
        "CaPause",
        "AcmeStatus, decoded in acme_status (src/relish/client.rs)",
        "#3434",
    ),
    (
        "Cleanup",
        "RehearsalRecord, decoded in rehearsal_finish (src/relish/client.rs)",
        "#3434",
    ),
    (
        "ClusterRollout",
        "ClusterDeployHistory, decoded in deploy_history (src/relish/client.rs)",
        "#3434",
    ),
    (
        "CommitInfo",
        "GitOpsStatus, decoded in gitops_status (src/relish/client.rs)",
        "#3434",
    ),
    (
        "ConfigFileSpec",
        "AppSpecView, decoded in app_spec (src/relish/client.rs)",
        "#3434",
    ),
    (
        "DeploySpec",
        "AppSpecView, decoded in app_spec (src/relish/client.rs)",
        "#3434",
    ),
    (
        "DeviceRequest",
        "AppSpecView, decoded in app_spec (src/relish/client.rs)",
        "#3434",
    ),
    (
        "DiffSummary",
        "GitOpsStatus, decoded in gitops_status (src/relish/client.rs)",
        "#3434",
    ),
    (
        "DrainOwner",
        "DrainStatus, decoded in drain_node (src/relish/client.rs)",
        "#3434",
    ),
    (
        "EgressSpec",
        "AppSpecView, decoded in app_spec (src/relish/client.rs)",
        "#3434",
    ),
    (
        "FailoverFacts",
        "MoveRecord, decoded in move_request (src/relish/client.rs)",
        "#3434",
    ),
    (
        "FaultAuthor",
        "FaultSummary, decoded in inject_fault (src/relish/client.rs)",
        "#3434",
    ),
    (
        "FaultGrant",
        "TokenListing, decoded in token_list (src/relish/client.rs)",
        "#3434",
    ),
    (
        "FaultType",
        "FaultSummary, decoded in inject_fault (src/relish/client.rs)",
        "#3434",
    ),
    (
        "Finding",
        "PolicyAudit, decoded in policy_audit (src/relish/client.rs)",
        "#3434",
    ),
    (
        "FirewallSpec",
        "AppSpecView, decoded in app_spec (src/relish/client.rs)",
        "#3434",
    ),
    (
        "ForcedStop",
        "DrainStatus, decoded in drain_node (src/relish/client.rs)",
        "#3434",
    ),
    (
        "GitOpsConfig",
        "GitOpsStatus, decoded in gitops_status (src/relish/client.rs)",
        "#3434",
    ),
    (
        "GitOpsOwnership",
        "GitOpsStatus, decoded in gitops_status (src/relish/client.rs)",
        "#3434",
    ),
    (
        "HealthSpec",
        "AppSpecView, decoded in app_spec (src/relish/client.rs)",
        "#3434",
    ),
    (
        "IngressSpec",
        "AppSpecView, decoded in app_spec (src/relish/client.rs)",
        "#3434",
    ),
    (
        "InitContainerSpec",
        "AppSpecView, decoded in app_spec (src/relish/client.rs)",
        "#3434",
    ),
    (
        "JobSpec",
        "ClusterExport, decoded in cluster_export (src/relish/client.rs)",
        "#3434",
    ),
    (
        "LeasedPlacement",
        "TestLease, decoded in create_test_lease (src/relish/client.rs)",
        "#3434",
    ),
    (
        "LeasedResource",
        "TestLease, decoded in create_test_lease (src/relish/client.rs)",
        "#3434",
    ),
    (
        "MetricsSpec",
        "AppSpecView, decoded in app_spec (src/relish/client.rs)",
        "#3434",
    ),
    (
        "MoveCause",
        "MoveRecord, decoded in move_request (src/relish/client.rs)",
        "#3434",
    ),
    (
        "MoveRecord",
        "MoveRecord, decoded in move_request (src/relish/client.rs)",
        "#3434",
    ),
    (
        "NamespaceSpec",
        "ClusterExport, decoded in cluster_export (src/relish/client.rs)",
        "#3434",
    ),
    (
        "NodeRetirement",
        "NodeRetirement, decoded in decommission_node (src/relish/client.rs)",
        "#3434",
    ),
    (
        "NodeStep",
        "ClusterDeployHistory, decoded in deploy_history (src/relish/client.rs)",
        "#3434",
    ),
    (
        "OsNodePhase",
        "OsRollout, decoded in status (src/relish/os.rs)",
        "#3434",
    ),
    (
        "OsNodeRecord",
        "OsRollout, decoded in status (src/relish/os.rs)",
        "#3434",
    ),
    (
        "OsRollout",
        "OsRollout, decoded in status (src/relish/os.rs)",
        "#3434",
    ),
    (
        "OsRolloutPhase",
        "OsRollout, decoded in status (src/relish/os.rs)",
        "#3434",
    ),
    (
        "OsRolloutStep",
        "OsRollout, decoded in status (src/relish/os.rs)",
        "#3434",
    ),
    (
        "Outcome",
        "RehearsalRecord, decoded in rehearsal_finish (src/relish/client.rs)",
        "#3434",
    ),
    (
        "PermissionSpec",
        "ClusterExport, decoded in cluster_export (src/relish/client.rs)",
        "#3434",
    ),
    (
        "PlacementSpec",
        "AppSpecView, decoded in app_spec (src/relish/client.rs)",
        "#3434",
    ),
    (
        "PolicySpec",
        "ClusterExport, decoded in cluster_export (src/relish/client.rs)",
        "#3434",
    ),
    (
        "Provenance",
        "AppSpecView, decoded in app_spec (src/relish/client.rs)",
        "#3434",
    ),
    (
        "QuotaError",
        "DesiredAppEvidence, decoded in desired_apps (src/relish/client.rs)",
        "#3434",
    ),
    (
        "RehearsalRecord",
        "RehearsalRecord, decoded in rehearsal_finish (src/relish/client.rs)",
        "#3434",
    ),
    (
        "RehearsedArchive",
        "RehearsalRecord, decoded in rehearsal_finish (src/relish/client.rs)",
        "#3434",
    ),
    (
        "ReleaseReason",
        "AddressListing, decoded in addresses (src/relish/client.rs)",
        "#3434",
    ),
    (
        "RenewalWindow",
        "AcmeStatus, decoded in acme_status (src/relish/client.rs)",
        "#3434",
    ),
    (
        "Replica",
        "MoveRecord, decoded in move_request (src/relish/client.rs)",
        "#3434",
    ),
    (
        "RestoreArchive",
        "MoveRecord, decoded in move_request (src/relish/client.rs)",
        "#3434",
    ),
    (
        "RestoreFrom",
        "AppSpecView, decoded in app_spec (src/relish/client.rs)",
        "#3434",
    ),
    (
        "RestoreFromArchive",
        "AppSpecView, decoded in app_spec (src/relish/client.rs)",
        "#3434",
    ),
    (
        "RestoreSource",
        "MoveRecord, decoded in move_request (src/relish/client.rs)",
        "#3434",
    ),
    (
        "RolloutBudget",
        "ClusterDeployHistory, decoded in deploy_history (src/relish/client.rs)",
        "#3434",
    ),
    (
        "RolloutFailure",
        "DesiredAppEvidence, decoded in desired_apps (src/relish/client.rs)",
        "#3434",
    ),
    (
        "RolloutSummary",
        "ClusterDeployHistory, decoded in deploy_history (src/relish/client.rs)",
        "#3434",
    ),
    (
        "RuntimeKnobs",
        "AppSpecView, decoded in app_spec (src/relish/client.rs)",
        "#3434",
    ),
    (
        "SidecarSpec",
        "AppSpecView, decoded in app_spec (src/relish/client.rs)",
        "#3434",
    ),
    (
        "StandbyCut",
        "MoveRecord, decoded in move_request (src/relish/client.rs)",
        "#3434",
    ),
    (
        "StandbySpec",
        "AppSpecView, decoded in app_spec (src/relish/client.rs)",
        "#3434",
    ),
    (
        "SyncHistoryEntry",
        "GitOpsStatus, decoded in gitops_status (src/relish/client.rs)",
        "#3434",
    ),
    (
        "SyncResult",
        "GitOpsStatus, decoded in gitops_status (src/relish/client.rs)",
        "#3434",
    ),
    (
        "SyncState",
        "GitOpsStatus, decoded in gitops_status (src/relish/client.rs)",
        "#3434",
    ),
    (
        "TestLease",
        "TestLease, decoded in create_test_lease (src/relish/client.rs)",
        "#3434",
    ),
    (
        "TestLeaseState",
        "TestLease, decoded in create_test_lease (src/relish/client.rs)",
        "#3434",
    ),
    (
        "Timings",
        "RehearsalRecord, decoded in rehearsal_finish (src/relish/client.rs)",
        "#3434",
    ),
    (
        "Transfer",
        "MoveRecord, decoded in move_request (src/relish/client.rs)",
        "#3434",
    ),
    (
        "Unschedulable",
        "DesiredAppEvidence, decoded in desired_apps (src/relish/client.rs)",
        "#3434",
    ),
    (
        "Validation",
        "RehearsalRecord, decoded in rehearsal_finish (src/relish/client.rs)",
        "#3434",
    ),
    (
        "VolumeSpec",
        "AppSpecView, decoded in app_spec (src/relish/client.rs)",
        "#3434",
    ),
];

/// What's wrong in the crate as it is.
fn crate_problems() -> Vec<String> {
    let sources = crate_sources();
    let (roots, mut problems) = roots(&sources, NOT_ANSWERS);
    let reach = reach(&definitions(&sources), &roots, SAME_NAME);
    problems.extend(reach.problems);
    problems.extend(overlap_problems(
        &reach.reached,
        &crate_walk().denying,
        EXCEPTIONS,
    ));
    problems
}

#[test]
fn no_answer_relish_decodes_is_a_replicated_type() {
    let problems = crate_problems();
    assert!(
        problems.is_empty(),
        "the API answers in src/answers.rs don't match the code:\n{}",
        problems.join("\n")
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sources(files: &[(&str, &str)]) -> Vec<(String, String)> {
        files
            .iter()
            .map(|(file, text)| (file.to_string(), text.to_string()))
            .collect()
    }

    fn root_names(files: &[(&str, &str)]) -> Vec<String> {
        roots(&sources(files), &[]).0.into_keys().collect()
    }

    #[test]
    fn a_client_method_returns_what_it_decoded() {
        let client = r#"
            impl Client {
                pub async fn moves(&self) -> Result<Vec<MoveListing>, RelishError> { todo!() }
                pub async fn stop(&self) -> Result<(), RelishError> { todo!() }
                pub fn base_url(&self) -> Result<Url, RelishError> { todo!() }
                pub async fn ping(&self) -> bool { true }
            }
        "#;
        assert_eq!(
            root_names(&[(CLIENT, client)]),
            ["MoveListing", "Vec"],
            "the success type of each async fn, and nothing from the others"
        );
        // The same method in another file says nothing about an answer.
        assert!(root_names(&[("src/relish/os.rs", client)]).is_empty());
    }

    #[test]
    fn a_decoding_call_names_its_type_anywhere_under_relish() {
        let commands = r#"
            async fn status(response: Response) {
                let rollouts = response.json::<OsRollouts>().await;
                let summary = serde_json::from_slice::<Summary>(&bytes);
                let nodes: Vec<NodeStatus> = other.json().await.unwrap();
                let config: NodeConfig = toml::from_str(&text).unwrap();
                let count: Total = compute(&nodes);
            }
        "#;
        assert_eq!(
            root_names(&[("src/relish/os.rs", commands)]),
            ["NodeStatus", "OsRollouts", "Summary", "Vec"],
            "TOML is a file a person wrote, and a plain `let` decodes nothing"
        );
        assert!(
            root_names(&[("src/bun/api.rs", commands)]).is_empty(),
            "only relish's own files are read"
        );
    }

    #[test]
    fn a_struct_inside_a_function_gives_its_fields_and_test_code_gives_nothing() {
        let client = r#"
            impl Client {
                async fn tokens(&self) {
                    #[derive(Deserialize)]
                    struct Listing { tokens: Vec<JoinTokenSummary> }
                    let listing: Listing = response.json().await.unwrap();
                }
            }
            #[cfg(test)]
            mod tests {
                async fn fixture() { let x = body.json::<Fixture>().await; }
            }
        "#;
        assert_eq!(root_names(&[(CLIENT, client)]), ["JoinTokenSummary", "Vec"]);
    }

    #[test]
    fn a_function_that_reads_a_file_is_left_out_and_a_stale_row_is_reported() {
        let files = sources(&[(
            "src/relish/bare_metal.rs",
            "fn expiry() { let state: SecurityState = serde_json::from_slice(&bytes).unwrap(); }",
        )]);
        assert_eq!(roots(&files, &[]).0.len(), 1);
        let listed = [("expiry", "src/relish/bare_metal.rs", "the bootstrap file")];
        let (found, stale) = roots(&files, &listed);
        assert!(found.is_empty() && stale.is_empty(), "{found:?} {stale:?}");
        let gone = [("gone", "src/relish/bare_metal.rs", "no such function")];
        let (found, stale) = roots(&files, &gone);
        assert_eq!(found.len(), 1);
        assert_eq!(stale.len(), 1, "{stale:?}");
        assert!(stale[0].starts_with("NOT_ANSWERS names gone"), "{stale:?}");
    }

    /// An answer `Listing` that carries `carried`, and a council `Entry`
    /// that carries `Record`.
    fn overlap(carried: &str) -> Vec<String> {
        let files = sources(&[
            (
                CLIENT,
                "impl Client { async fn list(&self) -> Result<Listing, E> { todo!() } }",
            ),
            (
                "src/api.rs",
                &format!("pub struct Listing {{ records: Vec<{carried}> }}"),
            ),
            (
                "src/log.rs",
                r#"
                    #[serde(deny_unknown_fields)]
                    pub struct Entry { record: Record }
                    #[serde(deny_unknown_fields)]
                    pub struct Record { size: u64 }
                    pub struct RecordView { size: u64 }
                "#,
            ),
        ]);
        let defined = definitions(&files);
        let replicated = crate::replicated::walk(
            &defined,
            crate::replicated::Rules {
                roots: &["Entry"],
                exceptions: &[],
                same_name: &[],
                foreign: &[],
            },
        );
        assert_eq!(replicated.problems, Vec::<String>::new());
        let reached = reach(&defined, &roots(&files, &[]).0, &[]);
        assert_eq!(reached.problems, Vec::<String>::new());
        overlap_problems(&reached.reached, &replicated.denying, EXCEPTED)
    }

    const EXCEPTED: &[(&str, &str, &str)] = &[("Record", "Listing, decoded in list", "#1")];

    #[test]
    fn an_answer_that_reaches_a_replicated_type_fails_unless_it_is_listed() {
        // Listed: passes.
        assert_eq!(overlap("Record"), Vec::<String>::new());
        // The answer got a type of its own: the row is stale.
        let stale = overlap("RecordView");
        assert_eq!(stale.len(), 1, "{stale:?}");
        assert!(
            stale[0].starts_with("Record is in EXCEPTIONS (#1)"),
            "{stale:?}"
        );
    }

    #[test]
    fn a_new_overlap_fails() {
        let files = sources(&[
            (
                CLIENT,
                "impl Client { async fn list(&self) -> Result<Entry, E> { todo!() } }",
            ),
            (
                "src/log.rs",
                "#[serde(deny_unknown_fields)] pub struct Entry { size: u64 }",
            ),
        ]);
        let defined = definitions(&files);
        let replicated: BTreeSet<(String, String)> =
            [("src/log.rs".to_string(), "Entry".to_string())].into();
        let reached = reach(&defined, &roots(&files, &[]).0, &[]);
        let problems = overlap_problems(&reached.reached, &replicated, &[]);
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(
            problems[0].starts_with("Entry (src/log.rs) is replicated")
                && problems[0].contains("Entry, decoded in list (src/relish/client.rs)"),
            "{problems:?}"
        );
    }

    #[test]
    fn a_name_defined_twice_means_the_one_beside_its_user_or_the_one_chosen() {
        let files = sources(&[
            (
                CLIENT,
                "impl Client { async fn get(&self) -> Result<Answer, E> { todo!() } }",
            ),
            (
                "src/api.rs",
                "pub struct Answer { state: State, kind: Kind } pub struct State { a: u8 }",
            ),
            (
                "src/ui.rs",
                "pub struct State { b: u8 } pub struct Kind { c: u8 }",
            ),
            ("src/log.rs", "pub struct Kind { d: u8 }"),
        ]);
        let defined = definitions(&files);
        let answer_roots = roots(&files, &[]).0;
        let found = reach(&defined, &answer_roots, &[]);
        // `State` is defined beside `Answer`, so that one is meant.
        assert!(
            found
                .reached
                .contains_key(&("src/api.rs".to_string(), "State".to_string()))
        );
        assert!(
            !found
                .reached
                .contains_key(&("src/ui.rs".to_string(), "State".to_string()))
        );
        // `Kind` isn't, so somebody has to say.
        assert_eq!(found.problems.len(), 1, "{:?}", found.problems);
        assert!(
            found.problems[0].contains("src/ui.rs and src/log.rs: say which in SAME_NAME")
                || found.problems[0].contains("src/log.rs and src/ui.rs: say which in SAME_NAME"),
            "{:?}",
            found.problems
        );
        let chosen = reach(&defined, &answer_roots, &[("Kind", "src/log.rs")]);
        assert_eq!(chosen.problems, Vec::<String>::new());
        assert!(
            chosen
                .reached
                .contains_key(&("src/log.rs".to_string(), "Kind".to_string()))
        );
        let stale = reach(
            &defined,
            &answer_roots,
            &[("Kind", "src/log.rs"), ("State", "src/ui.rs")],
        );
        assert_eq!(stale.problems.len(), 1, "{:?}", stale.problems);
        assert!(
            stale.problems[0].starts_with("SAME_NAME says State"),
            "{:?}",
            stale.problems
        );
    }
}
