//! Every type the council replicates refuses a field it doesn't know
//! (#3403), checked mechanically.
//!
//! A Raft log entry is a `RaftRequest` and a snapshot is a `DesiredState`.
//! Both are JSON, and serde skips a JSON key that matches no field unless
//! the type says `#[serde(deny_unknown_fields)]`. A follower that skips a
//! field applies less than the node that wrote the entry, and the replicas
//! differ without an error anywhere. So every type those two carry, at any
//! depth, has the attribute, or is in [`EXCEPTIONS`] with the reason it
//! can't.
//!
//! The attribute only covers the type it sits on, which is why the check
//! has to walk. It parses `src/` with `syn`, as `formats` and
//! `blocking_rule` do, and collects every struct, enum and type alias
//! outside test code. Starting from [`ROOTS`], it reads the type of each
//! field, takes every name in it (`Option<Box<MoveChange>>` names `Option`,
//! `Box` and `MoveChange`), and looks each one up by its last path segment.
//! A name `src/` defines is walked in turn. A name it doesn't define has to
//! be a primitive or in [`FOREIGN`]; a name it defines twice has to be in
//! [`SAME_NAME`]. Nothing is skipped quietly: a type the walk can't place
//! fails the test until somebody has said what it is.
//!
//! What it asks of a type it reaches:
//!
//! - a struct with named fields, or an enum with a struct-like variant,
//!   carries `deny_unknown_fields` or is in [`EXCEPTIONS`];
//! - a tuple or unit struct, and an enum with only unit and tuple variants,
//!   has no field names to check, so nothing is asked of it;
//! - `#[serde(transparent)]` has no field names on the wire either;
//! - `#[serde(from = "T")]` and `try_from` decode as `T`, so the walk
//!   goes on through `T` and not through the type's own fields;
//! - a field marked `#[serde(skip)]` or `skip_deserializing` is never read,
//!   so its type isn't followed.
//!
//! The source check proves the attribute is written. [`SAMPLES`] proves it
//! works: one JSON sample per type, with a field named `surprise`, that has
//! to fail to decode for that reason. The two lists are compared, so a type
//! with the attribute and no sample fails too.
//!
//! What the check can't see: a type a macro generates, and a hand-written
//! `Deserialize`. The first shows up as a name `src/` doesn't define. The
//! second is a struct with named fields and no attribute, so it needs an
//! exception, which is where its reason gets written down.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use syn::visit::Visit;

/// One struct, enum or type alias in `src/`, as far as this check reads it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Definition {
    /// Its name, without a path.
    pub(crate) name: String,
    /// The file that defines it, from the crate root.
    pub(crate) file: String,
    /// The line of its name.
    pub(crate) line: usize,
    /// Whether JSON names its fields: a struct with named fields, or an
    /// enum with at least one struct-like variant.
    pub(crate) names_fields: bool,
    /// `#[serde(deny_unknown_fields)]`.
    pub(crate) denies: bool,
    /// `#[serde(transparent)]`: it encodes as its one field.
    pub(crate) transparent: bool,
    /// The types of `#[serde(from = "..")]` and `try_from`: it decodes as
    /// these.
    pub(crate) decodes_as: BTreeSet<String>,
    /// Every type name in the fields serde reads.
    pub(crate) mentions: BTreeSet<String>,
}

/// The lists a walk is checked against.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Rules<'a> {
    /// The types to start from.
    pub(crate) roots: &'a [&'a str],
    /// Types that can't take the attribute, each with the reason.
    pub(crate) exceptions: &'a [(&'a str, &'a str)],
    /// For a name `src/` defines more than once: the file whose definition
    /// the replicated types mean. A name may have several rows.
    pub(crate) same_name: &'a [(&'a str, &'a str)],
    /// Names `src/` doesn't define, each with where it comes from.
    pub(crate) foreign: &'a [(&'a str, &'a str)],
}

/// What a walk found.
#[derive(Debug, Default)]
pub(crate) struct Walk {
    /// Every reached type that names its fields and has the attribute, as
    /// `(file, name)`.
    pub(crate) denying: BTreeSet<(String, String)>,
    /// Every reached definition, as `(file, name)`.
    pub(crate) reached: BTreeSet<(String, String)>,
    /// What's wrong, one line each. Empty when the lists match the code.
    pub(crate) problems: Vec<String>,
}

/// Names the language defines, which never need a row in [`FOREIGN`].
const PRIMITIVES: &[&str] = &[
    "bool", "char", "str", "String", "u8", "u16", "u32", "u64", "u128", "usize", "i8", "i16",
    "i32", "i64", "i128", "isize", "f32", "f64", "Self",
];

/// The words of an attribute's arguments: `rename_all = "snake_case"`
/// gives `rename_all` and `snake_case`.
fn words(attr: &syn::Attribute) -> Vec<String> {
    attr.meta
        .require_list()
        .map(|list| {
            list.tokens
                .to_string()
                .split(|c: char| !c.is_alphanumeric() && c != '_')
                .filter(|word| !word.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// Whether any `#[serde(..)]` attribute in `attrs` has `word` as an
/// argument.
fn serde_says(attrs: &[syn::Attribute], word: &str) -> bool {
    attrs
        .iter()
        .filter(|attr| attr.path().is_ident("serde"))
        .any(|attr| words(attr).iter().any(|found| found == word))
}

/// Every type name in `ty`, by last path segment: `Option<Box<Move>>`
/// gives `Option`, `Box` and `Move`.
#[derive(Default)]
struct Names {
    found: BTreeSet<String>,
}

impl<'ast> Visit<'ast> for Names {
    fn visit_type_path(&mut self, node: &'ast syn::TypePath) {
        if let Some(last) = node.path.segments.last() {
            self.found.insert(last.ident.to_string());
        }
        syn::visit::visit_type_path(self, node);
    }
}

/// The type names in `ty`.
pub(crate) fn names_in(ty: &syn::Type) -> BTreeSet<String> {
    let mut names = Names::default();
    names.visit_type(ty);
    names.found
}

/// The types a container's `#[serde(from = "..")]` and `try_from` name.
fn decodes_as(attrs: &[syn::Attribute]) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    for attr in attrs.iter().filter(|attr| attr.path().is_ident("serde")) {
        // A malformed attribute wouldn't compile, so an error here only
        // means serde grew an argument this doesn't know how to skip.
        let _ = attr.parse_nested_meta(|meta| {
            let proxy = meta.path.is_ident("from") || meta.path.is_ident("try_from");
            if meta.input.peek(syn::Token![=]) {
                let value: syn::LitStr = meta.value()?.parse()?;
                if proxy && let Ok(ty) = value.parse::<syn::Type>() {
                    found.extend(names_in(&ty));
                }
            } else if meta.input.peek(syn::token::Paren) {
                let _skipped: proc_macro2::TokenStream = {
                    let content;
                    syn::parenthesized!(content in meta.input);
                    content.parse()?
                };
            }
            Ok(())
        });
    }
    found
}

/// Reads the fields serde decodes: their type names, and whether any is
/// named.
#[derive(Default)]
struct Fields {
    mentions: BTreeSet<String>,
    named: bool,
}

impl Fields {
    fn read(&mut self, fields: &syn::Fields) {
        self.named |= matches!(fields, syn::Fields::Named(_));
        for field in fields {
            let skipped =
                serde_says(&field.attrs, "skip") || serde_says(&field.attrs, "skip_deserializing");
            if !skipped {
                self.mentions.extend(names_in(&field.ty));
            }
        }
    }
}

/// Collects the definitions of one file, outside its test code.
struct Collector<'a> {
    file: &'a str,
    found: Vec<Definition>,
}

impl Collector<'_> {
    fn add(
        &mut self,
        ident: &syn::Ident,
        attrs: &[syn::Attribute],
        generics: &syn::Generics,
        fields: Fields,
    ) {
        let parameters: BTreeSet<String> = generics
            .type_params()
            .map(|parameter| parameter.ident.to_string())
            .collect();
        self.found.push(Definition {
            name: ident.to_string(),
            file: self.file.to_string(),
            line: ident.span().start().line,
            names_fields: fields.named,
            denies: serde_says(attrs, "deny_unknown_fields"),
            transparent: serde_says(attrs, "transparent"),
            decodes_as: decodes_as(attrs),
            mentions: fields
                .mentions
                .into_iter()
                .filter(|name| !parameters.contains(name))
                .collect(),
        });
    }
}

impl<'ast> Visit<'ast> for Collector<'_> {
    fn visit_item_mod(&mut self, node: &'ast syn::ItemMod) {
        if !crate::formats::is_test_only(&node.attrs) {
            syn::visit::visit_item_mod(self, node);
        }
    }

    fn visit_item_struct(&mut self, node: &'ast syn::ItemStruct) {
        if crate::formats::is_test_only(&node.attrs) {
            return;
        }
        let mut fields = Fields::default();
        fields.read(&node.fields);
        self.add(&node.ident, &node.attrs, &node.generics, fields);
    }

    fn visit_item_enum(&mut self, node: &'ast syn::ItemEnum) {
        if crate::formats::is_test_only(&node.attrs) {
            return;
        }
        let mut fields = Fields::default();
        for variant in &node.variants {
            if !serde_says(&variant.attrs, "skip") {
                fields.read(&variant.fields);
            }
        }
        self.add(&node.ident, &node.attrs, &node.generics, fields);
    }

    fn visit_item_type(&mut self, node: &'ast syn::ItemType) {
        if crate::formats::is_test_only(&node.attrs) {
            return;
        }
        let fields = Fields {
            mentions: names_in(&node.ty),
            named: false,
        };
        self.add(&node.ident, &node.attrs, &node.generics, fields);
    }

    // A type inside a function body can't be a field of a type outside it.
    fn visit_item_fn(&mut self, _: &'ast syn::ItemFn) {}
    fn visit_item_impl(&mut self, _: &'ast syn::ItemImpl) {}
}

/// Every struct, enum and type alias in `sources`, each a file's path and
/// text, outside test code.
pub(crate) fn definitions(sources: &[(String, String)]) -> Vec<Definition> {
    let mut found = Vec::new();
    for (file, text) in sources {
        let parsed = syn::parse_file(text).unwrap_or_else(|error| panic!("{file}: {error}"));
        let mut collector = Collector {
            file,
            found: Vec::new(),
        };
        collector.visit_file(&parsed);
        found.append(&mut collector.found);
    }
    found
}

/// Walk `definitions` from the roots and check every type reached against
/// `rules`.
pub(crate) fn walk(definitions: &[Definition], rules: Rules<'_>) -> Walk {
    let mut by_name: BTreeMap<&str, Vec<&Definition>> = BTreeMap::new();
    for definition in definitions {
        by_name
            .entry(&definition.name)
            .or_default()
            .push(definition);
    }
    let mut found = Walk::default();
    let mut used_exceptions = BTreeSet::new();
    let mut used_same_name = BTreeSet::new();
    let mut used_foreign = BTreeSet::new();
    // Each name to look up, with who mentioned it, for the message.
    let mut queue: VecDeque<(String, String)> = rules
        .roots
        .iter()
        .map(|root| (root.to_string(), "the list of roots".to_string()))
        .collect();
    let mut looked_up = BTreeSet::new();

    while let Some((name, mentioned_by)) = queue.pop_front() {
        if !looked_up.insert(name.clone()) {
            continue;
        }
        let candidates = by_name.get(name.as_str()).cloned().unwrap_or_default();
        let chosen: Vec<&Definition> = match candidates.len() {
            0 => {
                if let Some(row) = rules.foreign.iter().find(|(foreign, _)| *foreign == name) {
                    used_foreign.insert(row.0);
                } else if !PRIMITIVES.contains(&name.as_str()) {
                    found.problems.push(format!(
                        "{name}, which {mentioned_by} carries, is defined nowhere in src/: add it \
                         to FOREIGN with where it comes from"
                    ));
                }
                continue;
            }
            1 => candidates,
            _ => {
                let chosen: Vec<&Definition> = candidates
                    .iter()
                    .copied()
                    .filter(|candidate| {
                        rules
                            .same_name
                            .iter()
                            .any(|(same, file)| *same == name && *file == candidate.file)
                    })
                    .collect();
                if chosen.is_empty() {
                    let files: Vec<&str> = candidates
                        .iter()
                        .map(|candidate| candidate.file.as_str())
                        .collect();
                    found.problems.push(format!(
                        "{name}, which {mentioned_by} carries, is defined in {}: say which in \
                         SAME_NAME",
                        files.join(" and ")
                    ));
                }
                for definition in &chosen {
                    used_same_name.insert((definition.name.as_str(), definition.file.as_str()));
                }
                chosen
            }
        };
        for definition in chosen {
            found
                .reached
                .insert((definition.file.clone(), definition.name.clone()));
            let here = format!(
                "{} ({}:{})",
                definition.name, definition.file, definition.line
            );
            let decoded_as_itself = definition.decodes_as.is_empty();
            if definition.names_fields && decoded_as_itself && !definition.transparent {
                let exception = rules
                    .exceptions
                    .iter()
                    .find(|(excepted, _)| *excepted == definition.name);
                match (definition.denies, exception) {
                    (true, None) => {
                        found
                            .denying
                            .insert((definition.file.clone(), definition.name.clone()));
                    }
                    (true, Some(_)) => found.problems.push(format!(
                        "{here} has deny_unknown_fields now: take it out of EXCEPTIONS"
                    )),
                    (false, Some(row)) => {
                        used_exceptions.insert(row.0);
                    }
                    (false, None) => found.problems.push(format!(
                        "{here} is replicated ({mentioned_by} carries it) and would drop a field \
                         it doesn't know: add #[serde(deny_unknown_fields)], or a row in \
                         EXCEPTIONS saying why it can't have it"
                    )),
                }
            }
            let next = if decoded_as_itself {
                &definition.mentions
            } else {
                &definition.decodes_as
            };
            for mentioned in next {
                queue.push_back((mentioned.clone(), definition.name.clone()));
            }
        }
    }

    for (name, _) in rules.exceptions {
        if !used_exceptions.contains(name) {
            found.problems.push(format!(
                "{name} is in EXCEPTIONS and needs no exception: it isn't replicated any more, \
                 or it has the attribute. Take the row out"
            ));
        }
    }
    for (name, file) in rules.same_name {
        if !used_same_name.contains(&(*name, *file)) {
            found.problems.push(format!(
                "SAME_NAME says {name} means the one in {file}, and the walk never had to \
                 choose it. Take the row out"
            ));
        }
    }
    for (name, _) in rules.foreign {
        if !used_foreign.contains(name) {
            found.problems.push(format!(
                "{name} is in FOREIGN and no replicated type carries it. Take the row out"
            ));
        }
    }
    found
}

/// Where the walk starts: a log entry and a snapshot.
pub(crate) const ROOTS: &[&str] = &["RaftRequest", "DesiredState"];

/// Replicated types that can't take `deny_unknown_fields`, each with the
/// reason. A row for a type that isn't replicated any more, or that has the
/// attribute, fails the test, so the list only shrinks.
pub(crate) const EXCEPTIONS: &[(&str, &str)] = &[
    (
        "ResourceRange",
        "never a JSON object: a config field encodes it as a string such as \"128Mi-512Mi\" through `cpu_range` or `memory_range`, so there's no field name to refuse",
    ),
    (
        "SecretReference",
        "never decoded by serde: `EnvValue` parses it out of a `PROVIDER[name:path]` string, and it has no Deserialize",
    ),
];

/// Names `src/` defines more than once, with the file whose definition the
/// replicated types mean.
pub(crate) const SAME_NAME: &[(&str, &str)] = &[
    ("AppChange", "src/proposal/types.rs"),
    ("Capability", "src/grill/knobs.rs"),
    ("Finding", "src/policy/mod.rs"),
    ("NodeRole", "src/upgrade/types.rs"),
    ("Outcome", "src/rehearsal/mod.rs"),
    ("PolicyAction", "src/config/policy.rs"),
    ("RunOutcome", "src/meat/job.rs"),
    ("RunRecord", "src/meat/job.rs"),
    ("Shared", "src/council/types.rs"),
    ("Timings", "src/rehearsal/mod.rs"),
    ("Transfer", "src/moves/types.rs"),
    ("WorkloadKind", "src/smoker/types.rs"),
];

/// Names the replicated types carry that `src/` doesn't define, with where
/// each comes from. Their encodings are theirs: serde's own for the `std`
/// types, which refuses unknown fields where it has fields at all
/// (`SystemTime`, `Duration`), and the dependency's for the rest.
pub(crate) const FOREIGN: &[(&str, &str)] = &[
    ("Arc", "std: encodes as what it points at"),
    ("BTreeMap", "std: a JSON object keyed by the map's keys"),
    ("BTreeSet", "std: a JSON array"),
    ("Box", "std: encodes as what it points at"),
    (
        "Duration",
        "std: serde's `{secs, nanos}`, which refuses other fields",
    ),
    ("HashMap", "std: a JSON object keyed by the map's keys"),
    ("Ipv4Addr", "std: a string"),
    (
        "LogId",
        "openraft: `{leader_id, index}`, openraft's format and not ours to tighten",
    ),
    (
        "Map",
        "serde_json: a free-form JSON object, a policy's default values",
    ),
    ("NonZeroU32", "std: a number"),
    ("Option", "std: the value or null"),
    ("PathBuf", "std: a string"),
    ("SocketAddr", "std: a string"),
    (
        "StoredMembership",
        "openraft: the council's membership, openraft's format and not ours to tighten",
    ),
    (
        "SystemTime",
        "std: serde's `{secs_since_epoch, nanos_since_epoch}`, which refuses other fields",
    ),
    (
        "Value",
        "serde_json: free-form JSON, a policy's default values",
    ),
    ("VecDeque", "std: a JSON array"),
    ("Vec", "std: a JSON array"),
    ("Version", "semver: a string"),
];

/// Replicated types with the attribute that no sample can name, because
/// they're private to their module. The source check covers them; their
/// own modules' tests decode them.
const PRIVATE: &[(&str, &str)] = &[
    ("src/config/template.rs", "FullParam"),
    ("src/meat/job.rs", "CatalogWire"),
    ("src/meat/task_array_store.rs", "ArraysWire"),
    ("src/meat/task_array_store.rs", "CohortWire"),
];

/// One type, and JSON it has to refuse.
struct Sample {
    /// The file that defines the type.
    file: &'static str,
    /// Its path, as written in [`SAMPLES`].
    path: &'static str,
    /// Decodes the sample as the type and gives serde's error, or says
    /// that it decoded.
    refusal: fn() -> String,
}

impl Sample {
    /// The type's name, without its path.
    fn name(&self) -> String {
        let path: String = self.path.split_whitespace().collect();
        path.rsplit("::").next().unwrap_or_default().to_string()
    }
}

/// What decoding `json` as `T` says.
fn refusal<T: serde::de::DeserializeOwned>(json: &str) -> String {
    match serde_json::from_str::<T>(json) {
        Ok(_) => "it decoded".to_string(),
        Err(error) => error.to_string(),
    }
}

macro_rules! sample {
    ($file:literal, $ty:ty, $json:literal) => {
        Sample {
            file: $file,
            path: stringify!($ty),
            refusal: || refusal::<$ty>($json),
        }
    };
}

/// A sample for every replicated type that has the attribute. Each is the
/// least JSON that reaches the type's fields (for an enum, one struct-like
/// variant) with a field named `surprise`. Nothing else is filled in: with
/// the attribute, serde refuses the unknown field as soon as it reads it;
/// without, it would go on to complain of a missing field, or decode.
const SAMPLES: &[Sample] = &[
    sample!(
        "src/address/types.rs",
        crate::address::types::AddressChange,
        r#"{"change":"declare","surprise":1}"#
    ),
    sample!(
        "src/address/types.rs",
        crate::address::types::AddressConflict,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/address/types.rs",
        crate::address::types::AddressMove,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/address/types.rs",
        crate::address::types::AddressSpec,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/address/types.rs",
        crate::address::types::FailoverAddress,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/address/types.rs",
        crate::address::types::FailoverAddresses,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/address/types.rs",
        crate::address::types::MoveRequest,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/address/types.rs",
        crate::address::types::ReleaseReason,
        r#"{"reason":"unhealthy","surprise":1}"#
    ),
    sample!(
        "src/bun/build_runner.rs",
        crate::bun::build_runner::BuildDurableState,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/bun/build_runner.rs",
        crate::bun::build_runner::BuildRecord,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/bun/build_runner.rs",
        crate::bun::build_runner::BuildState,
        r#"{"status":"completed","surprise":1}"#
    ),
    sample!(
        "src/cluster/cordon.rs",
        crate::cluster::cordon::CordonMark,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/cluster/drain.rs",
        crate::cluster::drain::DrainOwner,
        r#"{"kind":"os_rollout","surprise":1}"#
    ),
    sample!(
        "src/cluster/drain.rs",
        crate::cluster::drain::DrainRecord,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/cluster/drain.rs",
        crate::cluster::drain::ForcedStop,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/cluster/retirement.rs",
        crate::cluster::retirement::NodeRetirement,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/config/app.rs",
        crate::config::app::AppSpec,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/config/app.rs",
        crate::config::app::AutoscaleSpec,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/config/app.rs",
        crate::config::app::DeploySpec,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/config/app.rs",
        crate::config::app::EgressSpec,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/config/app.rs",
        crate::config::app::FirewallSpec,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/config/app.rs",
        crate::config::app::HealthSpec,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/config/app.rs",
        crate::config::app::IngressSpec,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/config/app.rs",
        crate::config::app::InitContainerSpec,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/config/app.rs",
        crate::config::app::MetricsSpec,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/config/app.rs",
        crate::config::app::PlacementSpec,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/config/app.rs",
        crate::config::app::RestoreFrom,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/config/app.rs",
        crate::config::app::RestoreFromArchive,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/config/app.rs",
        crate::config::app::SidecarSpec,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/config/build.rs",
        crate::config::build::BuildSpec,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/config/job.rs",
        crate::config::job::JobSpec,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/config/mod.rs",
        crate::config::Config,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/config/namespace.rs",
        crate::config::namespace::NamespaceSpec,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/config/permission.rs",
        crate::config::permission::PermissionSpec,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/config/policy.rs",
        crate::config::policy::PolicySpec,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/config/template.rs",
        crate::config::template::Provenance,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/config/template.rs",
        crate::config::template::TemplateSpec,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/config/types.rs",
        crate::config::types::ConfigFileSpec,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/config/types.rs",
        crate::config::types::VolumeSpec,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/council/types.rs",
        crate::council::types::AutoscaleOverride,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/council/types.rs",
        crate::council::types::CouncilNodeInfo,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/council/types.rs",
        crate::council::types::DesiredState,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/council/types.rs",
        crate::council::types::QuotaBlockedApp,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/council/types.rs",
        crate::council::types::RaftRequest,
        r#"{"AppSpec":{"surprise":1}}"#
    ),
    sample!(
        "src/council/types.rs",
        crate::council::types::VolumeHold,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/council/types.rs",
        crate::council::types::ReplacesPaused,
        r#"{"Resume":{"surprise":1}}"#
    ),
    sample!(
        "src/council/types.rs",
        crate::council::types::UnschedulableApp,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/grill/knobs.rs",
        crate::grill::knobs::DeviceRequest,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/grill/knobs.rs",
        crate::grill::knobs::RuntimeKnobs,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/grill/mod.rs",
        crate::grill::RuntimeExecution,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/lettuce/types.rs",
        crate::lettuce::types::CommitInfo,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/lettuce/types.rs",
        crate::lettuce::types::DiffSummary,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/lettuce/types.rs",
        crate::lettuce::types::GitOpsConfig,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/lettuce/types.rs",
        crate::lettuce::types::GitOpsOwnership,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/lettuce/types.rs",
        crate::lettuce::types::StoredGitOpsConfig,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/lettuce/types.rs",
        crate::lettuce::types::SyncHistoryEntry,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/lettuce/types.rs",
        crate::lettuce::types::SyncResult,
        r#"{"PartialSuccess":{"surprise":1}}"#
    ),
    sample!(
        "src/lettuce/types.rs",
        crate::lettuce::types::SyncState,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/meat/batch_ids.rs",
        crate::meat::batch_ids::BatchIds,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/meat/deploy_types.rs",
        crate::meat::deploy_types::AppRollouts,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/meat/deploy_types.rs",
        crate::meat::deploy_types::ClusterRollout,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/meat/deploy_types.rs",
        crate::meat::deploy_types::NodeStep,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/meat/deploy_types.rs",
        crate::meat::deploy_types::ReplicaStep,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/meat/deploy_types.rs",
        crate::meat::deploy_types::RolloutAdvance,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/meat/deploy_types.rs",
        crate::meat::deploy_types::RolloutBudget,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/meat/deploy_types.rs",
        crate::meat::deploy_types::RolloutFailure,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/meat/deploy_types.rs",
        crate::meat::deploy_types::RolloutSummary,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/meat/deploy_types.rs",
        crate::meat::deploy_types::StepHolder,
        r#"{"move":{"surprise":1}}"#
    ),
    sample!(
        "src/meat/job.rs",
        crate::meat::job::CronPolicy,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/meat/job.rs",
        crate::meat::job::DefinitionRecord,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/meat/job.rs",
        crate::meat::job::JobDefinition,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/meat/job.rs",
        crate::meat::job::JobWrite,
        r#"{"Put":{"surprise":1}}"#
    ),
    sample!(
        "src/meat/job.rs",
        crate::meat::job::RunOutcome,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/meat/job.rs",
        crate::meat::job::RunRecord,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/meat/job.rs",
        crate::meat::job::RunTrigger,
        r#"{"manual":{"surprise":1}}"#
    ),
    sample!(
        "src/meat/job.rs",
        crate::meat::job::SkipReason,
        r#"{"overlap":{"surprise":1}}"#
    ),
    sample!(
        "src/meat/job.rs",
        crate::meat::job::SkippedOccurrence,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/meat/job_deploy.rs",
        crate::meat::job_deploy::DeploymentRecord,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/meat/quota.rs",
        crate::meat::quota::QuotaError,
        r#"{"CpuExceeded":{"surprise":1}}"#
    ),
    sample!(
        "src/meat/task_array.rs",
        crate::meat::task_array::TaskArraySpec,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/meat/task_array_state.rs",
        crate::meat::task_array_state::ChunkResult,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/meat/task_array_state.rs",
        crate::meat::task_array_state::RetryCauses,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/meat/task_array_state.rs",
        crate::meat::task_array_state::TaskArrayState,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/meat/task_array_store.rs",
        crate::meat::task_array_store::TaskArrayRecord,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/meat/task_array_store.rs",
        crate::meat::task_array_store::TaskArrayWrite,
        r#"{"RegisterJobs":{"surprise":1}}"#
    ),
    sample!(
        "src/meat/task_array_store.rs",
        crate::meat::task_array_store::TaskManifest,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/meat/types.rs",
        crate::meat::types::AppId,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/meat/types.rs",
        crate::meat::types::Placement,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/meat/types.rs",
        crate::meat::types::Resources,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/meat/types.rs",
        crate::meat::types::SchedulingDecision,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/meat/types.rs",
        crate::meat::types::Unschedulable,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/moves/types.rs",
        crate::moves::types::FailoverFacts,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/moves/types.rs",
        crate::moves::types::MoveCause,
        r#"{"kind":"drain","surprise":1}"#
    ),
    sample!(
        "src/moves/types.rs",
        crate::moves::types::MoveChange,
        r#"{"change":"request","surprise":1}"#
    ),
    sample!(
        "src/moves/types.rs",
        crate::moves::types::MoveRecord,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/moves/types.rs",
        crate::moves::types::Moves,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/moves/types.rs",
        crate::moves::types::Replica,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/moves/types.rs",
        crate::moves::types::RestoreArchive,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/moves/types.rs",
        crate::moves::types::RestoreSource,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/moves/types.rs",
        crate::moves::types::Transfer,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/moves/writer_lease.rs",
        crate::moves::writer_lease::RecoveredCouncil,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/onion/catalog.rs",
        crate::onion::catalog::CatalogBackend,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/onion/catalog.rs",
        crate::onion::catalog::CatalogService,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/onion/catalog.rs",
        crate::onion::catalog::EndpointCatalog,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/onion/catalog.rs",
        crate::onion::catalog::EndpointChanges,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/onion/producer.rs",
        crate::onion::producer::ProducerRetirements,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/onion/withdrawal.rs",
        crate::onion::withdrawal::EndpointWithdrawal,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/onion/withdrawal.rs",
        crate::onion::withdrawal::EndpointWithdrawals,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/onion/withdrawal.rs",
        crate::onion::withdrawal::ServiceWithdrawal,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/os/rollout.rs",
        crate::os::rollout::OsNodePhase,
        r#"{"DrainStalled":{"surprise":1}}"#
    ),
    sample!(
        "src/os/rollout.rs",
        crate::os::rollout::OsNodeRecord,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/os/rollout.rs",
        crate::os::rollout::OsRollout,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/os/rollout.rs",
        crate::os::rollout::OsRolloutPhase,
        r#"{"Paused":{"surprise":1}}"#
    ),
    sample!(
        "src/os/rollout.rs",
        crate::os::rollout::OsRolloutStep,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/pickle/types.rs",
        crate::pickle::types::AttachSignature,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/pickle/types.rs",
        crate::pickle::types::DeleteTag,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/pickle/types.rs",
        crate::pickle::types::ExpireManifest,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/pickle/types.rs",
        crate::pickle::types::GcReport,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/pickle/types.rs",
        crate::pickle::types::ImageCopyConfirmation,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/pickle/types.rs",
        crate::pickle::types::ImageManifest,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/pickle/types.rs",
        crate::pickle::types::ImageSignature,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/pickle/types.rs",
        crate::pickle::types::LayerDescriptor,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/pickle/types.rs",
        crate::pickle::types::ManifestCatalog,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/pickle/types.rs",
        crate::pickle::types::ManifestCommit,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/pickle/types.rs",
        crate::pickle::types::PruneTag,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/pickle/types.rs",
        crate::pickle::types::SigningMethod,
        r#"{"Keyless":{"surprise":1}}"#
    ),
    sample!(
        "src/pickle/types.rs",
        crate::pickle::types::TagRecord,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/policy/mod.rs",
        crate::policy::Finding,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/proposal/lease.rs",
        crate::proposal::lease::AgentLease,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/proposal/lease.rs",
        crate::proposal::lease::AgentLeases,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/proposal/lease.rs",
        crate::proposal::lease::LeaseHolder,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/proposal/lease.rs",
        crate::proposal::lease::LeaseRequest,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/proposal/lease.rs",
        crate::proposal::lease::LeaseTarget,
        r#"{"kind":"app","surprise":1}"#
    ),
    sample!(
        "src/proposal/machine.rs",
        crate::proposal::machine::Proposals,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/proposal/types.rs",
        crate::proposal::types::AppChange,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/proposal/types.rs",
        crate::proposal::types::AppRevision,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/proposal/types.rs",
        crate::proposal::types::Approval,
        r#"{"by":"policy","surprise":1}"#
    ),
    sample!(
        "src/proposal/types.rs",
        crate::proposal::types::BlastRadius,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/proposal/types.rs",
        crate::proposal::types::FailedReason,
        r#"{"why":"stale","surprise":1}"#
    ),
    sample!(
        "src/proposal/types.rs",
        crate::proposal::types::FaultTarget,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/proposal/types.rs",
        crate::proposal::types::FieldChange,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/proposal/types.rs",
        crate::proposal::types::Principal,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/proposal/types.rs",
        crate::proposal::types::Proposal,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/proposal/types.rs",
        crate::proposal::types::ProposalKind,
        r#"{"kind":"undo","surprise":1}"#
    ),
    sample!(
        "src/proposal/types.rs",
        crate::proposal::types::ProposalState,
        r#"{"state":"applied","surprise":1}"#
    ),
    sample!(
        "src/proposal/types.rs",
        crate::proposal::types::UndoPlan,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/rehearsal/mod.rs",
        crate::rehearsal::Cleanup,
        r#"{"status":"unconfirmed","surprise":1}"#
    ),
    sample!(
        "src/rehearsal/mod.rs",
        crate::rehearsal::Outcome,
        r#"{"status":"failed","surprise":1}"#
    ),
    sample!(
        "src/rehearsal/mod.rs",
        crate::rehearsal::RehearsalRecord,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/rehearsal/mod.rs",
        crate::rehearsal::Rehearsals,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/rehearsal/mod.rs",
        crate::rehearsal::RehearsedArchive,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/rehearsal/mod.rs",
        crate::rehearsal::Timings,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/rehearsal/mod.rs",
        crate::rehearsal::Validation,
        r#"{"kind":"command","surprise":1}"#
    ),
    sample!(
        "src/sesame/types.rs",
        crate::sesame::types::AgeKeypair,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/sesame/types.rs",
        crate::sesame::types::ApiToken,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/sesame/types.rs",
        crate::sesame::types::CaState,
        r#"{"Retiring":{"surprise":1}}"#
    ),
    sample!(
        "src/sesame/types.rs",
        crate::sesame::types::CertificateAuthority,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/sesame/types.rs",
        crate::sesame::types::Crl,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/sesame/types.rs",
        crate::sesame::types::CrlEntry,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/sesame/types.rs",
        crate::sesame::types::FaultGrant,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/sesame/types.rs",
        crate::sesame::types::JoinToken,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/sesame/types.rs",
        crate::sesame::types::NodeLeafRecord,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/sesame/types.rs",
        crate::sesame::types::OidcSigningConfig,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/sesame/types.rs",
        crate::sesame::types::PendingIntermediate,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/sesame/types.rs",
        crate::sesame::types::PreviousSecret,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/sesame/types.rs",
        crate::sesame::types::ResealedSecret,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/sesame/types.rs",
        crate::sesame::types::RetiringOidcKey,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/sesame/types.rs",
        crate::sesame::types::SecretSeal,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/sesame/types.rs",
        crate::sesame::types::SecurityState,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/sesame/types.rs",
        crate::sesame::types::TokenRotation,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/sesame/types.rs",
        crate::sesame::types::TokenScope,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/sesame/types.rs",
        crate::sesame::types::WrappedKey,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/smoker/reservation.rs",
        crate::smoker::reservation::NodeFaultReservation,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/smoker/reservation.rs",
        crate::smoker::reservation::NodeFaultReservations,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/smoker/types.rs",
        crate::smoker::types::FaultAuthor,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/smoker/types.rs",
        crate::smoker::types::FaultRequest,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/smoker/types.rs",
        crate::smoker::types::FaultType,
        r#"{"type":"Delay","surprise":1}"#
    ),
    sample!(
        "src/standby/failover.rs",
        crate::standby::failover::FailoverChange,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/standby/spec.rs",
        crate::standby::spec::StandbySpec,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/standby/types.rs",
        crate::standby::types::NewVolumeInPlace,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/standby/types.rs",
        crate::standby::types::StandbyChange,
        r#"{"change":"assign","surprise":1}"#
    ),
    sample!(
        "src/standby/types.rs",
        crate::standby::types::StandbyCut,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/standby/types.rs",
        crate::standby::types::StandbyRecord,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/standby/types.rs",
        crate::standby::types::Standbys,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/standby/types.rs",
        crate::standby::types::WholeCut,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/testkit/lease.rs",
        crate::testkit::lease::LeasedPlacement,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/testkit/lease.rs",
        crate::testkit::lease::LeasedResource,
        r#"{"kind":"app","surprise":1}"#
    ),
    sample!(
        "src/testkit/lease.rs",
        crate::testkit::lease::TestLease,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/testkit/lease.rs",
        crate::testkit::lease::TestLeaseState,
        r#"{"status":"cleaning","surprise":1}"#
    ),
    sample!(
        "src/upgrade/types.rs",
        crate::upgrade::types::ClusterUpgradePhase,
        r#"{"Paused":{"surprise":1}}"#
    ),
    sample!(
        "src/upgrade/types.rs",
        crate::upgrade::types::ClusterUpgradeState,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/upgrade/types.rs",
        crate::upgrade::types::DirectiveRetry,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/upgrade/types.rs",
        crate::upgrade::types::NodeUpgradePhase,
        r#"{"Failed":{"surprise":1}}"#
    ),
    sample!(
        "src/upgrade/types.rs",
        crate::upgrade::types::NodeUpgradeRecord,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/upgrade/types.rs",
        crate::upgrade::types::PlatformBinary,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/wrapper/acme/state.rs",
        crate::wrapper::acme::state::AcmeAccount,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/wrapper/acme/state.rs",
        crate::wrapper::acme::state::AcmeCertificate,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/wrapper/acme/state.rs",
        crate::wrapper::acme::state::AcmeChallenge,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/wrapper/acme/state.rs",
        crate::wrapper::acme::state::AcmeChange,
        r#"{"Settings":{"surprise":1}}"#
    ),
    sample!(
        "src/wrapper/acme/state.rs",
        crate::wrapper::acme::state::AcmeHostStatus,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/wrapper/acme/state.rs",
        crate::wrapper::acme::state::AcmeSettings,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/wrapper/acme/state.rs",
        crate::wrapper::acme::state::AcmeState,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/wrapper/acme/state.rs",
        crate::wrapper::acme::state::CaPause,
        r#"{"surprise":1}"#
    ),
    sample!(
        "src/wrapper/acme/state.rs",
        crate::wrapper::acme::state::RenewalWindow,
        r#"{"surprise":1}"#
    ),
];

/// Every source file's text, by its path from the crate root.
pub(crate) fn crate_sources() -> Vec<(String, String)> {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    crate::blocking_rule::source_files(root)
        .into_iter()
        .map(|file| {
            let relative = file.strip_prefix(root).unwrap().display().to_string();
            (relative, std::fs::read_to_string(&file).unwrap())
        })
        .collect()
}

/// The walk over the crate as it is.
pub(crate) fn crate_walk() -> Walk {
    walk(
        &definitions(&crate_sources()),
        Rules {
            roots: ROOTS,
            exceptions: EXCEPTIONS,
            same_name: SAME_NAME,
            foreign: FOREIGN,
        },
    )
}

#[test]
fn every_replicated_type_refuses_unknown_fields_or_says_why() {
    let problems = crate_walk().problems;
    assert!(
        problems.is_empty(),
        "the replicated types in src/replicated.rs don't match the code:\n{}",
        problems.join("\n")
    );
}

#[test]
fn every_sample_is_refused_for_its_unknown_field() {
    let wrong: Vec<String> = SAMPLES
        .iter()
        .filter_map(|sample| {
            let said = (sample.refusal)();
            (!said.contains("unknown field `surprise`"))
                .then(|| format!("{} ({}): {said}", sample.path, sample.file))
        })
        .collect();
    assert!(
        wrong.is_empty(),
        "these types read past a field they don't know:\n{}",
        wrong.join("\n")
    );
}

#[test]
fn every_replicated_type_with_the_attribute_has_a_sample() {
    let sampled: BTreeSet<(String, String)> = SAMPLES
        .iter()
        .map(|sample| (sample.file.to_string(), sample.name()))
        .chain(
            PRIVATE
                .iter()
                .map(|(file, name)| (file.to_string(), name.to_string())),
        )
        .collect();
    assert_eq!(
        SAMPLES.len() + PRIVATE.len(),
        sampled.len(),
        "a type is in SAMPLES or PRIVATE twice"
    );
    let denying = crate_walk().denying;
    let missing: Vec<_> = denying.difference(&sampled).collect();
    let stale: Vec<_> = sampled.difference(&denying).collect();
    assert!(
        missing.is_empty() && stale.is_empty(),
        "replicated types with the attribute and no sample: {missing:?}\n\
         samples for types the walk doesn't reach, or that lost the attribute: {stale:?}"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The walk over made-up source, from the root `Entry`.
    fn walked(source: &str, rules: Rules<'_>) -> Walk {
        walk(
            &definitions(&[("src/log.rs".to_string(), source.to_string())]),
            rules,
        )
    }

    const PLAIN: Rules<'static> = Rules {
        roots: &["Entry"],
        exceptions: &[],
        same_name: &[],
        foreign: &[("Option", "std"), ("Box", "std"), ("Vec", "std")],
    };

    const STRICT: &str = r#"
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        pub enum Entry {
            Put { record: Option<Box<Record>> },
            Drop(Vec<Key>),
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "snake_case", deny_unknown_fields)]
        pub struct Record { key: Key, size: u64 }
        #[derive(Deserialize)]
        pub struct Key(String);
    "#;

    #[test]
    fn a_tree_where_every_named_field_is_guarded_passes() {
        let found = walked(STRICT, PLAIN);
        assert_eq!(found.problems, Vec::<String>::new());
        let denying: Vec<&str> = found
            .denying
            .iter()
            .map(|(_, name)| name.as_str())
            .collect();
        assert_eq!(denying, ["Entry", "Record"]);
        assert_eq!(found.reached.len(), 3, "the tuple struct is walked too");
    }

    #[test]
    fn a_carried_type_without_the_attribute_fails() {
        let source = STRICT.replace(
            r#"#[serde(rename_all = "snake_case", deny_unknown_fields)]"#,
            r#"#[serde(rename_all = "snake_case")]"#,
        );
        let problems = walked(&source, PLAIN).problems;
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(
            problems[0].starts_with("Record (src/log.rs:"),
            "{problems:?}"
        );
        assert!(problems[0].contains("Entry carries it"), "{problems:?}");
    }

    #[test]
    fn a_type_reached_only_through_a_tuple_struct_is_still_checked() {
        let source = r#"
            #[serde(deny_unknown_fields)]
            pub struct Entry { wrapped: Wrapper }
            pub struct Wrapper(Inner);
            pub type Inner = Deep;
            pub struct Deep { value: u8 }
        "#;
        let problems = walked(source, PLAIN_NO_FOREIGN).problems;
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(problems[0].starts_with("Deep (src/log.rs:"), "{problems:?}");
    }

    const PLAIN_NO_FOREIGN: Rules<'static> = Rules {
        roots: &["Entry"],
        exceptions: &[],
        same_name: &[],
        foreign: &[],
    };

    #[test]
    fn an_enum_needs_the_attribute_only_for_a_struct_like_variant() {
        let units = r#"
            #[serde(deny_unknown_fields)]
            pub struct Entry { phase: Phase }
            pub enum Phase { Pending, Failed(String) }
        "#;
        assert_eq!(
            walked(units, PLAIN_NO_FOREIGN).problems,
            Vec::<String>::new()
        );
        let named = units.replace("Failed(String)", "Failed { reason: String }");
        let problems = walked(&named, PLAIN_NO_FOREIGN).problems;
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(problems[0].starts_with("Phase "), "{problems:?}");
    }

    #[test]
    fn an_exception_passes_and_a_stale_one_fails() {
        let source = r#"
            #[serde(deny_unknown_fields)]
            pub struct Entry { range: Range }
            pub struct Range { low: u64, high: u64 }
        "#;
        let excepted = Rules {
            exceptions: &[("Range", "encoded as a string")],
            ..PLAIN_NO_FOREIGN
        };
        assert_eq!(walked(source, excepted).problems, Vec::<String>::new());

        // It got the attribute: the row has to go.
        let fixed = source.replace(
            "pub struct Range",
            "#[serde(deny_unknown_fields)] pub struct Range",
        );
        let problems = walked(&fixed, excepted).problems;
        assert!(
            problems
                .iter()
                .any(|problem| problem.contains("take it out of EXCEPTIONS")),
            "{problems:?}"
        );

        // It isn't carried any more, or doesn't exist.
        let gone = source.replace("range: Range", "range: u64");
        for source in [
            gone.clone(),
            gone.replace("pub struct Range { low: u64, high: u64 }", ""),
        ] {
            let problems = walked(&source, excepted).problems;
            assert_eq!(problems.len(), 1, "{problems:?}");
            assert!(
                problems[0].starts_with("Range is in EXCEPTIONS"),
                "{problems:?}"
            );
        }
    }

    #[test]
    fn a_name_defined_twice_has_to_be_chosen() {
        let sources = [
            (
                "src/log.rs".to_string(),
                "#[serde(deny_unknown_fields)] pub struct Entry { state: State }".to_string(),
            ),
            (
                "src/log/state.rs".to_string(),
                "#[serde(deny_unknown_fields)] pub struct State { term: u64 }".to_string(),
            ),
            (
                "src/ui.rs".to_string(),
                "pub struct State { scroll: u16 }".to_string(),
            ),
        ];
        let defined = definitions(&sources);
        let problems = walk(&defined, PLAIN_NO_FOREIGN).problems;
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(
            problems[0].contains("src/log/state.rs and src/ui.rs: say which in SAME_NAME"),
            "{problems:?}"
        );

        let chosen = Rules {
            same_name: &[("State", "src/log/state.rs")],
            ..PLAIN_NO_FOREIGN
        };
        let found = walk(&defined, chosen);
        assert_eq!(found.problems, Vec::<String>::new());
        assert!(
            !found
                .reached
                .contains(&("src/ui.rs".to_string(), "State".to_string()))
        );

        // A row the walk never needs is stale.
        let stale = Rules {
            same_name: &[("State", "src/log/state.rs"), ("Entry", "src/log.rs")],
            ..PLAIN_NO_FOREIGN
        };
        let problems = walk(&defined, stale).problems;
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(
            problems[0].starts_with("SAME_NAME says Entry"),
            "{problems:?}"
        );
    }

    #[test]
    fn a_name_src_does_not_define_has_to_be_listed_as_foreign() {
        let source = "#[serde(deny_unknown_fields)] pub struct Entry { at: LogId<u64> }";
        let problems = walked(source, PLAIN_NO_FOREIGN).problems;
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(
            problems[0].starts_with("LogId, which Entry carries"),
            "{problems:?}"
        );

        let listed = Rules {
            foreign: &[("LogId", "openraft")],
            ..PLAIN_NO_FOREIGN
        };
        assert_eq!(walked(source, listed).problems, Vec::<String>::new());

        let stale = Rules {
            foreign: &[("LogId", "openraft"), ("Uuid", "uuid")],
            ..PLAIN_NO_FOREIGN
        };
        let problems = walked(source, stale).problems;
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(
            problems[0].starts_with("Uuid is in FOREIGN"),
            "{problems:?}"
        );
    }

    #[test]
    fn a_skipped_field_and_test_code_are_not_followed() {
        let source = r#"
            #[serde(deny_unknown_fields)]
            pub struct Entry {
                #[serde(skip)]
                cache: Cache,
                #[serde(default, skip_serializing_if = "Option::is_none")]
                note: Option<Note>,
            }
            pub struct Cache { hits: u64 }
            #[serde(deny_unknown_fields)]
            pub struct Note { text: String }
            #[cfg(test)]
            mod tests {
                pub struct Note { other: u8 }
            }
        "#;
        let found = walked(source, PLAIN);
        assert_eq!(
            found.problems,
            [
                "Box is in FOREIGN and no replicated type carries it. Take the row out",
                "Vec is in FOREIGN and no replicated type carries it. Take the row out"
            ]
        );
        assert!(!found.reached.iter().any(|(_, name)| name == "Cache"));
    }

    #[test]
    fn a_type_that_decodes_as_another_is_walked_through_that_one() {
        let source = r#"
            #[serde(deny_unknown_fields)]
            pub struct Entry { set: Chunks }
            #[serde(try_from = "ChunksWire", into = "ChunksWire")]
            pub struct Chunks { index: Index }
            pub struct Index { never_decoded: u8 }
            pub struct ChunksWire { ranges: u8 }
        "#;
        let problems = walked(source, PLAIN_NO_FOREIGN).problems;
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(
            problems[0].starts_with("ChunksWire (src/log.rs:"),
            "{problems:?}"
        );
    }

    #[test]
    fn a_transparent_struct_has_no_field_names_to_guard() {
        let source = r#"
            #[serde(deny_unknown_fields)]
            pub struct Entry { id: Id }
            #[serde(transparent)]
            pub struct Id { raw: u64 }
        "#;
        assert_eq!(
            walked(source, PLAIN_NO_FOREIGN).problems,
            Vec::<String>::new()
        );
    }

    #[test]
    fn a_generic_parameter_is_not_a_type_to_look_up() {
        let source = r#"
            #[serde(deny_unknown_fields)]
            pub struct Entry { page: Page<u64> }
            #[serde(deny_unknown_fields)]
            pub struct Page<T> { items: T }
        "#;
        assert_eq!(
            walked(source, PLAIN_NO_FOREIGN).problems,
            Vec::<String>::new()
        );
    }
}
