//! `relish agent explain --restart | --placement | --refusal | --rules`:
//! why the cluster made a decision.
//!
//! A finding (`relish agent explain crashloop`) says what `wtf` thinks is
//! wrong. A decision is something the cluster did: it put `web-1` on
//! `node-2`, it restarted `web-0`, it refused a deploy. The node or leader
//! that decided recorded the rule and the evidence on the spot
//! ([`crate::bun::decisions`]); this module reads those records back from
//! the events ring and the audit log, through the same merge as the
//! timeline, and says what the rule means and where in the source it's
//! decided.
//!
//! A decision the records no longer hold is reported as not found, with
//! how far back the records reach. It's never reconstructed or guessed.

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::Serialize;

use super::budget::Rendered;
use super::diagnose::{
    ExplainData, ManualPointer, SourceSite, load_bundle, manual_pointer, show_step,
};
use super::envelope::{AgentError, BuildInfo, CommandName, ErrorCode, NextStep};
use super::source::{Answer, Bundle, ItemKind, enclosing_items, production_lines, render_answer};
use super::timeline::{self, Scope, SourceState, TimelineEntry, Window};
use super::untrusted::Untrusted;
use crate::bun::decisions::{self, DecisionKind, RULES};
use crate::bun::diagnostics::DesiredAppEvidence;
use crate::bun::summary::{
    UnseenReplicas, describe_unknown, unseen_cover_shortfall, unseen_replicas,
};
use crate::relish::client::BunClient;

/// The file that holds the rule catalogue. It names every rule, so it's
/// skipped when looking for where one is decided.
pub const CATALOGUE_FILE: &str = "src/bun/decisions.rs";

/// The most decisions one answer lists, newest first.
pub const MAX_DECISIONS: usize = 10;

/// The most related events a decision carries.
const MAX_RELATED: usize = 5;

/// How far before a decision a related event may be, in seconds.
const RELATED_SECONDS: u64 = 120;

/// `relish agent explain`'s flags: a finding id, or one decision question.
#[derive(Debug, Clone, clap::Args)]
pub struct ExplainArgs {
    /// A finding id, e.g. `crashloop`. Reads only this binary.
    #[arg(conflicts_with_all = ["restart", "placement", "refusal", "rules"])]
    pub id: Option<String>,
    /// Why this instance restarted: `web-0` or `default__web-0`.
    #[arg(long, value_name = "INSTANCE", conflicts_with_all = ["placement", "refusal", "rules"])]
    pub restart: Option<String>,
    /// Why this instance (`web-0`) is on its node, or has none; for an app
    /// (`web`), every replica.
    #[arg(long, value_name = "INSTANCE|APP", conflicts_with_all = ["refusal", "rules"])]
    pub placement: Option<String>,
    /// Why deploys of this app were refused.
    #[arg(long, value_name = "APP", conflicts_with = "rules")]
    pub refusal: Option<String>,
    /// Every decision rule: meaning, evidence and where it's decided.
    #[arg(long)]
    pub rules: bool,
    /// The namespace of the instance or app.
    #[arg(long, default_value = "default")]
    pub namespace: String,
}

/// A decision question.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Question {
    /// Why an instance restarted.
    Restart(Instance),
    /// Why an instance is where it is.
    Placement(Instance),
    /// Why each replica of an app is where it is, or has no node (#2795).
    AppPlacement { app: String, namespace: String },
    /// Why an app's deploys were refused.
    Refusal { app: String, namespace: String },
}

/// An instance, by its full id and its app.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Instance {
    /// The full id, `namespace__app-ordinal`.
    pub id: String,
    /// Its app.
    pub app: String,
    /// Its namespace.
    pub namespace: String,
}

impl Instance {
    /// The instance `name` names in `namespace`: `web-0` or the full
    /// `default__web-0`, whose namespace wins.
    pub fn parse(name: &str, namespace: &str) -> Result<Self, AgentError> {
        let id = if name.contains("__") {
            name.to_string()
        } else {
            format!("{namespace}__{name}")
        };
        let identity = crate::grill::InstanceIdentity::parse(&id).ok_or_else(|| {
            AgentError::new(ErrorCode::Usage, format!("{name:?} isn't an instance name"))
                .with_hint("name it as the app and its ordinal, e.g. web-0 or default__web-0")
        })?;
        Ok(Instance {
            id,
            app: identity.app,
            namespace: identity.namespace,
        })
    }
}

impl Question {
    /// The question `args` ask, or `None` when they ask about a finding.
    pub fn from_args(args: &ExplainArgs) -> Result<Option<Self>, AgentError> {
        if let Some(name) = &args.restart {
            return Ok(Some(Question::Restart(Instance::parse(
                name,
                &args.namespace,
            )?)));
        }
        if let Some(name) = &args.placement {
            return Ok(Some(Question::placement(name, &args.namespace)?));
        }
        Ok(args.refusal.as_ref().map(|app| Question::Refusal {
            app: app.clone(),
            namespace: args.namespace.clone(),
        }))
    }

    /// The placement question `name` asks: an instance's, when it names one
    /// (`web-0`, `default__web-0`), else an app's (`reports`). Agents ask
    /// about the app far more often than about one replica (#2795).
    pub fn placement(name: &str, namespace: &str) -> Result<Self, AgentError> {
        match Instance::parse(name, namespace) {
            Ok(instance) => Ok(Question::Placement(instance)),
            Err(error) if name.contains("__") => Err(error),
            Err(_) if !crate::config::validate::valid_workload_label(name) => Err(AgentError::new(
                ErrorCode::Usage,
                format!("{name:?} isn't an app or an instance name"),
            )
            .with_hint("name an app (web) or one of its instances (web-0 or default__web-0)")),
            Err(_) => Ok(Question::AppPlacement {
                app: name.to_string(),
                namespace: namespace.to_string(),
            }),
        }
    }

    fn app(&self) -> (&str, &str) {
        match self {
            Question::Restart(instance) | Question::Placement(instance) => {
                (&instance.app, &instance.namespace)
            }
            Question::Refusal { app, namespace } | Question::AppPlacement { app, namespace } => {
                (app, namespace)
            }
        }
    }

    fn kind(&self) -> DecisionKind {
        match self {
            Question::Restart(_) => DecisionKind::Restart,
            Question::Placement(_) | Question::AppPlacement { .. } => DecisionKind::Placement,
            Question::Refusal { .. } => DecisionKind::Refusal,
        }
    }

    /// The rule of `entry`'s decision, when it's one this question is about.
    fn asks_about(&self, entry: &TimelineEntry) -> Option<&'static decisions::DecisionRule> {
        let rule = entry.rule.as_deref().and_then(decisions::rule)?;
        // A restart question also hears why the instance was withdrawn and
        // put back, which comes before a health restart (#634).
        let health_for_restart =
            matches!(self, Question::Restart(_)) && rule.kind == DecisionKind::Health;
        if rule.kind != self.kind() && !health_for_restart {
            return None;
        }
        let about = match self {
            Question::Restart(instance) => entry.details.get("instance") == Some(&instance.id),
            // A placement rule with no per-instance evidence is about the
            // whole app: why an instance has no node yet.
            Question::Placement(instance) => {
                entry.details.contains_key(&instance.id)
                    || !rule.evidence.iter().any(|(key, _)| *key == "<instance>")
            }
            // The timeline was already narrowed to the app.
            Question::Refusal { .. } | Question::AppPlacement { .. } => true,
        };
        about.then_some(rule)
    }

    fn describe(&self) -> String {
        match self {
            Question::Restart(instance) => format!("restart of {}", instance.id),
            Question::Placement(instance) => format!("placement of {}", instance.id),
            Question::AppPlacement { app, namespace } => {
                format!("placement of {app} in {namespace}")
            }
            Question::Refusal { app, namespace } => {
                format!("refused deploy of {app} in {namespace}")
            }
        }
    }
}

/// One decision the cluster made, with the rule and the evidence.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct DecisionData {
    /// What it was about.
    pub kind: DecisionKind,
    /// The rule's stable id, e.g. `restart.health_failed`.
    pub rule: String,
    /// What the rule says.
    pub meaning: String,
    /// When, in Unix seconds.
    pub timestamp: u64,
    /// The app.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub app: Option<String>,
    /// The app's namespace.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub namespace: Option<String>,
    /// The node that decided: the leader for a placement, the instance's
    /// node for a restart, the API node for a refusal.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub node: Option<String>,
    /// Who asked, for a refused deploy.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub principal: Option<String>,
    /// The evidence the rule compared, one value per key; the rule's
    /// `evidence` in `--rules` says what each key means.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub evidence: BTreeMap<String, String>,
    /// What an agent wrote into the record, a lease's purpose or a
    /// proposal's reason, kept out of `evidence`. Absent when there's none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub author_text: Option<Untrusted>,
    /// The record's own message, which can quote an app.
    pub message: Untrusted,
    /// Where the rule is decided, when the source bundle could be read.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decided_in: Option<SourceSite>,
    /// The record, as the timeline names it.
    pub reference: String,
    /// What else happened to the same app on the same node in the two
    /// minutes before, newest first.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub related: Vec<RelatedEvent>,
}

// #2795.
/// Where an app's replicas are and why, for `explain --placement APP`:
/// what the scheduler holds now, and each replica's newest
/// recorded placement.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, JsonSchema)]
pub struct AppPlacement {
    /// The replicas the app wants now; absent when the scheduler's view
    /// couldn't be read.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wanted: Option<u32>,
    /// The replicas placed now; absent when unread.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub placed: Option<u32>,
    /// How many of them each node holds now.
    pub nodes: BTreeMap<String, u32>,
    /// Why the replicas past `placed` have no node, when some haven't:
    /// `no_room`, `no_label_match` and the rest of `placement.short`'s
    /// reasons, the namespace quota that has no room, or the node that holds
    /// its volume and can't take it, in a sentence. Absent when the
    /// only replicas missing sit on an unreachable node: see `unknown`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unplaced_reason: Option<String>,
    // #2867.
    /// Replicas placed on nodes gossip calls suspect or dead: they may
    /// still run there, but nobody can see them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unseen: Vec<UnseenReplicas>,
    /// When `unseen` is all the app is short of, its state is unknown, not
    /// unplaced: where the replicas are and since when, then why the
    /// scheduler can't move them, as `relish apps` says it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unknown: Option<String>,
    /// Why the scheduler can't move the `unseen` replicas elsewhere, as
    /// `unplaced_reason` would name it, when it recorded the app as short
    /// only because of them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cannot_move_reason: Option<String>,
    /// Each replica's newest recorded placement decision, by instance. A
    /// replica a scale-down has since removed can still be listed; one
    /// whose decision has left the records isn't.
    pub replicas: Vec<ReplicaPlacement>,
}

/// One replica's newest recorded placement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct ReplicaPlacement {
    /// The instance, e.g. `default__web-1`.
    pub instance: String,
    /// The node the decision put it on.
    pub node: String,
    /// The decision's rule, e.g. `placement.scored`.
    pub rule: String,
    /// When, in Unix seconds.
    pub timestamp: u64,
}

impl AppPlacement {
    /// Each replica of `app` in `namespace` that `entries` (newest first)
    /// placed, with its newest decision. The scheduler's view is filled in
    /// by [`AppPlacement::with_scheduler`].
    fn from_records(app: &str, namespace: &str, entries: &[TimelineEntry]) -> Self {
        let prefix = format!("{namespace}__{app}-");
        let mut replicas: Vec<ReplicaPlacement> = Vec::new();
        for entry in entries {
            let Some(rule) = entry.rule.as_deref().and_then(decisions::rule) else {
                continue;
            };
            if rule.kind != DecisionKind::Placement {
                continue;
            }
            for (key, value) in &entry.details {
                let is_replica = key.starts_with(&prefix)
                    && crate::grill::InstanceIdentity::parse(key)
                        .is_some_and(|identity| identity.app == app);
                if !is_replica || replicas.iter().any(|seen| &seen.instance == key) {
                    continue;
                }
                // Every placement rule's value starts with the node, then
                // `:` and why: `node-2: 0 of its replicas there, ...`.
                let node = value.split(':').next().unwrap_or(value).trim();
                replicas.push(ReplicaPlacement {
                    instance: key.clone(),
                    node: node.to_string(),
                    rule: rule.id.to_string(),
                    timestamp: entry.timestamp,
                });
            }
        }
        // `web-2` before `web-10`.
        replicas
            .sort_by(|a, b| (a.instance.len(), &a.instance).cmp(&(b.instance.len(), &b.instance)));
        AppPlacement {
            replicas,
            ..AppPlacement::default()
        }
    }

    /// This placement with what the scheduler holds for the app now.
    /// `unreachable` is the nodes gossip calls suspect or dead, with since
    /// when: replicas the scheduler keeps there because it can't move them
    /// make the app unknown, not short (#2867).
    pub fn with_scheduler(
        mut self,
        app: &DesiredAppEvidence,
        unreachable: &BTreeMap<String, Option<u64>>,
    ) -> Self {
        self.wanted = Some(app.desired_replicas);
        self.placed = Some(app.scheduled_replicas);
        self.nodes = app.placements.clone();
        self.unseen = unseen_replicas(&app.placements, unreachable);
        let unseen_count = self
            .unseen
            .iter()
            .fold(0u32, |sum, unseen| sum.saturating_add(unseen.replicas));
        let reachable = app.scheduled_replicas.saturating_sub(unseen_count);
        let reason_word = |short: &crate::bun::diagnostics::ReportedShortfall| {
            serde_json::to_value(&short.reason)
                .ok()
                .and_then(|reason| reason.as_str().map(str::to_string))
        };
        if unseen_cover_shortfall(app.desired_replicas, reachable, &self.unseen) {
            self.unknown = Some(describe_unknown(&self.unseen, app.unschedulable.as_ref()));
            self.cannot_move_reason = app.unschedulable.as_ref().and_then(reason_word);
            return self;
        }
        let short = app.scheduled_replicas < app.desired_replicas;
        self.unplaced_reason = match (&app.unschedulable, &app.blocked) {
            (Some(short), _) => reason_word(short),
            (None, Some(quota)) => Some(format!("quota: {quota}")),
            (None, None) if short => app.volume_home_problem.explain(short),
            (None, None) => None,
        };
        self
    }
}

/// An event shortly before a decision.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct RelatedEvent {
    /// When, in Unix seconds.
    pub timestamp: u64,
    /// Its kind, e.g. `health`.
    pub kind: String,
    /// What it says.
    pub message: Untrusted,
}

/// One decision rule.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct RuleData {
    /// The rule's stable id.
    pub id: String,
    /// What it's about.
    pub kind: DecisionKind,
    /// What it says.
    pub meaning: String,
    /// The evidence it records.
    pub evidence: Vec<EvidenceKey>,
    /// Where it's decided, when the source bundle could be read.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decided_in: Option<SourceSite>,
    /// The manual section that covers it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub manual: Option<ManualPointer>,
}

/// One evidence key a rule records.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct EvidenceKey {
    /// The key; `<instance>` stands for an instance id.
    pub key: String,
    /// What its value says.
    pub meaning: String,
}

/// Every line under `src/`, outside tests and the catalogue, that names the
/// rule `id` as a string literal, with the function each sits in.
pub fn rule_sites(bundle: &Bundle, id: &str) -> Vec<SourceSite> {
    let needle = format!("\"{id}\"");
    bundle
        .texts()
        // Only a file that names it is worth reading as Rust.
        .filter(|(path, text)| is_production_source(path) && text.contains(&needle))
        .flat_map(|(path, text)| {
            let lines = production_lines(text);
            lines
                .iter()
                .enumerate()
                .filter(|(_, line)| line.contains(&needle))
                .map(|(index, _)| {
                    let line = index + 1;
                    let function = enclosing_items(&lines, line)
                        .into_iter()
                        .rev()
                        .find(|item| item.kind == ItemKind::Fn);
                    SourceSite {
                        path: path.to_string(),
                        line,
                        function_line: function.as_ref().map(|item| item.line),
                        function: function.map(|item| item.name),
                        permalink: bundle.permalink(path, &format!("L{line}")),
                    }
                })
                .collect::<Vec<_>>()
        })
        .collect()
}

/// Whether `path` is Rust that ships: under `src/`, not the catalogue and
/// not a file of tests.
fn is_production_source(path: &str) -> bool {
    path.starts_with("src/")
        && path.ends_with(".rs")
        && path != CATALOGUE_FILE
        && !path.ends_with("tests.rs")
        && !path.contains("/tests/")
}

/// Where `id` is decided: the first site that names it.
pub fn decided_in(bundle: &Bundle, id: &str) -> Option<SourceSite> {
    rule_sites(bundle, id).into_iter().next()
}

/// Every rule, as `--rules` lists it.
pub fn rules(bundle: Option<&Bundle>) -> Answer<ExplainData> {
    let rules = RULES
        .iter()
        .map(|rule| RuleData {
            id: rule.id.to_string(),
            kind: rule.kind,
            meaning: rule.meaning.to_string(),
            evidence: rule
                .evidence
                .iter()
                .map(|(key, meaning)| EvidenceKey {
                    key: key.to_string(),
                    meaning: meaning.to_string(),
                })
                .collect(),
            decided_in: bundle.and_then(|bundle| decided_in(bundle, rule.id)),
            manual: bundle.and_then(|bundle| manual_pointer(bundle, rule.id)),
        })
        .collect();
    Answer {
        data: ExplainData {
            rules,
            ..ExplainData::default()
        },
        next: Vec::new(),
        warnings: Vec::new(),
    }
}

/// Answer `question` from what the cluster recorded. Pure, so the tests
/// run it over fixtures.
pub fn decisions(
    question: &Question,
    inputs: timeline::Inputs,
    bundle: Option<&Bundle>,
) -> Answer<ExplainData> {
    let (app, namespace) = question.app();
    let scope = Scope {
        window: Window {
            since: 0,
            until: u64::MAX,
        },
        app: Some(app),
        namespace: Some(namespace),
        limit: usize::MAX,
    };
    let merged = timeline::timeline(inputs, &scope).data;
    let entries = merged.entries;
    let found: Vec<DecisionData> = entries
        .iter()
        .filter_map(|entry| Some((entry, question.asks_about(entry)?)))
        .take(MAX_DECISIONS)
        .map(|(entry, rule)| decision(entry, rule, &entries, bundle))
        .collect();
    let sources: Vec<SourceState> = merged.sources;
    let not_found = found.is_empty().then(|| not_found(question, &sources));
    let placement = match question {
        Question::AppPlacement { app, namespace } => {
            Some(AppPlacement::from_records(app, namespace, &entries))
        }
        _ => None,
    };
    let mut next = Vec::new();
    if let Some(newest) = found.first() {
        next.push(NextStep {
            run: format!(
                "relish agent timeline --app {} --namespace {} --since {} --until {}",
                super::shell_quote(app),
                super::shell_quote(namespace),
                newest.timestamp.saturating_sub(600),
                newest.timestamp
            ),
            why: "what else changed in the ten minutes before it".to_string(),
            read_only: true,
        });
        if let Some(site) = &newest.decided_in {
            next.push(show_step(
                &site.path,
                site.function_line.unwrap_or(site.line),
                super::diagnose::CODE_STEP_WHY,
            ));
        }
    } else {
        next.push(NextStep {
            run: format!(
                "relish agent timeline --app {} --namespace {}",
                super::shell_quote(app),
                super::shell_quote(namespace)
            ),
            why: format!("everything recorded about {app} in the last hour"),
            read_only: true,
        });
    }
    Answer {
        data: ExplainData {
            decisions: found,
            sources,
            not_found,
            placement,
            ..ExplainData::default()
        },
        next,
        warnings: Vec::new(),
    }
}

/// `question` with an instance-shaped name read as the app it names: `web-2`
/// is an instance of `web` unless the scheduler (`apps`) holds an app
/// called `web-2` and none called `web`.
pub fn resolve(question: Question, apps: &[DesiredAppEvidence]) -> Question {
    let instance = match question {
        Question::Placement(instance) => instance,
        other => return other,
    };
    let whole = instance
        .id
        .split_once("__")
        .map_or("", |(_, name)| name)
        .to_string();
    let namespace = instance.namespace.as_str();
    if find_app(apps, &whole, namespace).is_some()
        && find_app(apps, &instance.app, namespace).is_none()
    {
        return Question::AppPlacement {
            app: whole,
            namespace: instance.namespace,
        };
    }
    Question::Placement(instance)
}

/// Answer a placement question, already [`resolve`]d, with what the
/// scheduler holds now (`apps`, `GET /v1/diagnostics/apps`) beside the
/// records.
///
/// An app the scheduler doesn't hold and no record names is `not_found`;
/// when the scheduler couldn't be read, the answer comes from the records
/// alone, with a warning.
pub fn placement(
    question: &Question,
    apps: Result<&[DesiredAppEvidence], &crate::relish::RelishError>,
    unreachable: &BTreeMap<String, Option<u64>>,
    inputs: timeline::Inputs,
    bundle: Option<&Bundle>,
) -> Result<Answer<ExplainData>, AgentError> {
    let mut answer = decisions(question, inputs, bundle);
    let Question::AppPlacement { app, namespace } = question else {
        return Ok(answer);
    };
    match apps {
        Err(error) => answer.warnings.push(format!(
            "/data/placement: the scheduler's view couldn't be read ({error}), so `wanted`, \
             `placed` and `nodes` are unknown and the replicas come from the records alone"
        )),
        Ok(apps) => match find_app(apps, app, namespace) {
            Some(now) => {
                answer.data.placement = answer
                    .data
                    .placement
                    .take()
                    .map(|placement| placement.with_scheduler(now, unreachable));
            }
            None if answer.data.decisions.is_empty() => {
                return Err(AgentError::new(
                    ErrorCode::NotFound,
                    format!("no app {app:?} in namespace {namespace:?}"),
                )
                .with_hint("relish agent context lists the apps; pass --namespace for another"));
            }
            None => answer.warnings.push(format!(
                "/data/placement: the scheduler holds no app {app:?} in {namespace:?} now; \
                 the decisions are from before it went"
            )),
        },
    }
    Ok(answer)
}

/// The app called `app` in `namespace` among `apps`.
fn find_app<'a>(
    apps: &'a [DesiredAppEvidence],
    app: &str,
    namespace: &str,
) -> Option<&'a DesiredAppEvidence> {
    apps.iter()
        .find(|held| held.app == app && held.namespace == namespace)
}

/// Why there's no answer: what was read, and how far back it reaches.
fn not_found(question: &Question, sources: &[SourceState]) -> String {
    let reach = sources
        .iter()
        .filter_map(|source| source.oldest)
        .min()
        .map_or_else(
            || "no records of this app were found at all".to_string(),
            |oldest| format!("the records read reach back to {oldest}"),
        );
    format!(
        "no {} is recorded; {reach}. Each node keeps its newest {} events in memory and \
         forgets them on restart, so an older decision may have left the records: unknown, \
         not \"didn't happen\"",
        question.describe(),
        crate::bun::events::EVENT_BUFFER_CAP
    )
}

fn decision(
    entry: &TimelineEntry,
    rule: &decisions::DecisionRule,
    entries: &[TimelineEntry],
    bundle: Option<&Bundle>,
) -> DecisionData {
    let mut evidence = entry.details.clone();
    evidence.remove(decisions::RULE_KEY);
    let related = entries
        .iter()
        .filter(|other| {
            other.reference != entry.reference
                && other.node == entry.node
                && other.timestamp <= entry.timestamp
                && entry.timestamp - other.timestamp <= RELATED_SECONDS
        })
        .take(MAX_RELATED)
        .map(|other| RelatedEvent {
            timestamp: other.timestamp,
            kind: other.kind.clone(),
            message: other.message.clone(),
        })
        .collect();
    DecisionData {
        kind: rule.kind,
        meaning: rule.meaning.to_string(),
        decided_in: bundle.and_then(|bundle| decided_in(bundle, rule.id)),
        rule: rule.id.to_string(),
        timestamp: entry.timestamp,
        app: entry.app.clone(),
        namespace: entry.namespace.clone(),
        node: entry.node.clone(),
        principal: entry.principal.clone(),
        evidence,
        author_text: entry.author_text.clone(),
        message: entry.message.clone(),
        reference: entry.reference.clone(),
        related,
    }
}

/// Run `relish agent explain` with its flags.
pub async fn run(args: &ExplainArgs, max_bytes: usize, rerun: &str) -> Rendered {
    if args.rules {
        let (bundle, warnings) = load_bundle();
        let build = bundle
            .as_ref()
            .map_or_else(BuildInfo::current, Bundle::build_info);
        return render_answer(
            CommandName::Explain,
            build,
            Ok(rules(bundle.as_ref())),
            &warnings,
            max_bytes,
            rerun,
        );
    }
    let question = match Question::from_args(args) {
        Ok(Some(question)) => question,
        Ok(None) => return super::diagnose::run_explain(args.id.as_deref(), max_bytes, rerun),
        Err(error) => {
            return render_answer::<()>(
                CommandName::Explain,
                BuildInfo::current(),
                Err(error),
                &[],
                max_bytes,
                rerun,
            );
        }
    };
    let client = BunClient::local().await;
    // An instance name can be an app's, so both placement questions read
    // the scheduler's view.
    let apps = match &question {
        Question::Placement(_) | Question::AppPlacement { .. } => Some(client.desired_apps().await),
        Question::Restart(_) | Question::Refusal { .. } => None,
    };
    let question = match &apps {
        Some(Ok(apps)) => resolve(question, apps),
        _ => question,
    };
    let (app, namespace) = question.app();
    let scope = Scope {
        window: Window {
            since: 0,
            until: timeline::now(),
        },
        app: Some(app),
        namespace: Some(namespace),
        limit: usize::MAX,
    };
    let inputs = timeline::collect(&client, &scope).await;
    let inputs = timeline::Inputs {
        deploys: None,
        ..inputs
    };
    if let (Err(error), Err(_)) = (&inputs.events, &inputs.audit) {
        return render_answer::<()>(
            CommandName::Explain,
            BuildInfo::current(),
            Err(AgentError::from(error)),
            &[],
            max_bytes,
            rerun,
        );
    }
    let (bundle, mut warnings) = load_bundle();
    let build = bundle
        .as_ref()
        .map_or_else(BuildInfo::current, Bundle::build_info);
    // Which nodes are unreachable, so replicas the scheduler keeps on one
    // read as unknown (#2867). Unread, nothing is: the answer is as before.
    let unreachable = match &question {
        Question::AppPlacement { .. } => match client.nodes().await {
            Ok(nodes) => crate::bun::summary::unreachable_nodes(&nodes),
            Err(error) => {
                warnings.push(format!(
                    "/data/placement: the nodes couldn't be read ({error}), so replicas on an \
                     unreachable node aren't told apart"
                ));
                BTreeMap::new()
            }
        },
        _ => BTreeMap::new(),
    };
    let answer = match &apps {
        Some(apps) => placement(
            &question,
            apps.as_deref(),
            &unreachable,
            inputs,
            bundle.as_ref(),
        ),
        None => Ok(decisions(&question, inputs, bundle.as_ref())),
    };
    render_answer(
        CommandName::Explain,
        build,
        answer,
        &warnings,
        max_bytes,
        rerun,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bun::audit::{AuditListing, AuditRecord};
    use crate::bun::cluster_view::ClusterEvents;
    use crate::bun::events::{ClusterEvent, EventKind, EventSeverity};
    use crate::relish::RelishError;
    use crate::relish::agent::DEFAULT_MAX_BYTES;
    use serde_json::Value;

    const NOW: u64 = 2_000_000;

    fn event(
        sequence: u64,
        timestamp: u64,
        kind: EventKind,
        message: &str,
        details: BTreeMap<String, String>,
    ) -> ClusterEvent {
        ClusterEvent {
            sequence,
            timestamp,
            kind,
            severity: EventSeverity::Warning,
            app: Some("web".to_string()),
            namespace: Some("default".to_string()),
            node: Some("node-1".to_string()),
            recorder: None,
            action: None,
            principal: None,
            source_address: None,
            details,
            message: message.to_string(),
        }
    }

    fn health_restart(sequence: u64, timestamp: u64, instance: &str) -> ClusterEvent {
        let decision = crate::bun::restart::restart_decision(
            "restart.health_failed",
            instance,
            2,
            &crate::bun::restart::RestartPolicy::default(),
        )
        .with("consecutive_failures", 3)
        .with("threshold", 3)
        .with("probe", "http port 8080 path /healthz")
        .with("interval_seconds", 10);
        event(
            sequence,
            timestamp,
            EventKind::Restart,
            &format!("instance {instance} restarted (attempt 2)"),
            decision.into_details(),
        )
    }

    fn inputs(events: Vec<ClusterEvent>, records: Vec<AuditRecord>) -> timeline::Inputs {
        timeline::Inputs {
            events: Ok(ClusterEvents {
                events,
                warnings: Vec::new(),
            }),
            audit: Ok(AuditListing {
                records,
                warnings: Vec::new(),
            }),
            deploys: None,
            os_rollouts: None,
        }
    }

    fn restart_question() -> Question {
        Question::Restart(Instance::parse("web-0", "default").unwrap())
    }

    fn render(answer: Answer<ExplainData>) -> Value {
        let rendered = render_answer(
            CommandName::Explain,
            BuildInfo {
                version: "0.2.8".to_string(),
                commit: None,
                dirty: None,
                source_digest: None,
            },
            Ok(answer),
            &[],
            DEFAULT_MAX_BYTES,
            "relish agent explain",
        );
        serde_json::from_str(&rendered.json).unwrap()
    }

    fn fixture_bundle() -> Bundle {
        super::super::diagnose::fixture::bundle_with(&[(
            "src/bun/agent/health_checks.rs",
            "fn restart_published_unhealthy() {\n    let rule = \"restart.health_failed\";\n}\n",
        )])
    }

    #[test]
    fn instances_are_named_short_or_in_full() {
        let short = Instance::parse("web-0", "payments").unwrap();
        assert_eq!(short.id, "payments__web-0");
        assert_eq!(
            (short.app.as_str(), short.namespace.as_str()),
            ("web", "payments")
        );
        let full = Instance::parse("default__api-12", "payments").unwrap();
        assert_eq!(full.id, "default__api-12");
        assert_eq!(full.namespace, "default");
        let error = Instance::parse("web", "default").unwrap_err();
        assert_eq!(error.code, ErrorCode::Usage);
    }

    #[test]
    fn snapshot_of_a_restart_decision() {
        let unhealthy = event(
            1,
            NOW - 30,
            EventKind::Health,
            "instance default__web-0 became unhealthy",
            BTreeMap::new(),
        );
        let bundle = fixture_bundle();
        let answer = decisions(
            &restart_question(),
            inputs(
                vec![unhealthy, health_restart(2, NOW, "default__web-0")],
                Vec::new(),
            ),
            Some(&bundle),
        );
        insta::assert_json_snapshot!(render(answer));
    }

    #[test]
    fn a_restart_answer_gives_the_rule_the_evidence_and_what_came_before() {
        let unhealthy = event(
            1,
            NOW - 30,
            EventKind::Health,
            "instance default__web-0 became unhealthy",
            BTreeMap::new(),
        );
        let other = health_restart(3, NOW - 5, "default__web-1");
        let bundle = fixture_bundle();
        let answer = decisions(
            &restart_question(),
            inputs(
                vec![unhealthy, other, health_restart(2, NOW, "default__web-0")],
                Vec::new(),
            ),
            Some(&bundle),
        );
        let data = &answer.data;
        assert_eq!(data.decisions.len(), 1, "web-1's restart isn't web-0's");
        let decision = &data.decisions[0];
        assert_eq!(decision.rule, "restart.health_failed");
        assert_eq!(decision.kind, DecisionKind::Restart);
        assert!(decision.meaning.contains("health check"));
        assert_eq!(decision.evidence["threshold"], "3");
        assert_eq!(decision.evidence["consecutive_failures"], "3");
        assert!(!decision.evidence.contains_key("rule"));
        let site = decision.decided_in.as_ref().unwrap();
        assert_eq!(site.path, "src/bun/agent/health_checks.rs");
        assert_eq!(
            site.function.as_deref(),
            Some("restart_published_unhealthy")
        );
        let related: Vec<&str> = decision.related.iter().map(|r| r.kind.as_str()).collect();
        assert_eq!(related, ["restart", "health"]);
        assert!(data.not_found.is_none());
        assert!(
            answer.next[0]
                .run
                .starts_with("relish agent timeline --app web")
        );
        // The decision already names the rule: the code is for checking it.
        let code = answer.next.last().unwrap();
        assert!(code.run.starts_with("relish agent source show"));
        assert!(code.why.starts_with("only if you suspect"), "{}", code.why);
    }

    #[test]
    fn a_restart_the_records_dont_hold_is_unknown_not_denied() {
        let answer = decisions(
            &restart_question(),
            inputs(
                vec![event(
                    1,
                    NOW - 900,
                    EventKind::Deploy,
                    "deployed",
                    BTreeMap::new(),
                )],
                Vec::new(),
            ),
            None,
        );
        assert!(answer.data.decisions.is_empty());
        let note = answer.data.not_found.unwrap();
        assert!(
            note.starts_with("no restart of default__web-0 is recorded"),
            "{note}"
        );
        assert!(
            note.contains(&format!("reach back to {}", NOW - 900)),
            "{note}"
        );
        assert!(note.contains("unknown, not \"didn't happen\""), "{note}");
    }

    #[test]
    fn a_placement_answer_names_the_instances_node_and_score() {
        let placed = crate::bun::decisions::Decision::new("placement.scored")
            .with("wanted", 3)
            .with("kept", 2)
            .with(
                "default__web-1",
                "node-2: 0 of its replicas there, score 72 (fit 60, labels 100, image 0, \
                 uptime 100); 3 nodes passed the filter; runner-up node-3 (1 of its replicas \
                 there, score 70)",
            );
        let mut placement = event(
            4,
            NOW - 60,
            EventKind::Placement,
            "placed default/web: default__web-1 on node-2",
            placed.into_details(),
        );
        placement.node = Some("node-leader".to_string());
        let question = Question::Placement(Instance::parse("web-1", "default").unwrap());
        let answer = decisions(&question, inputs(vec![placement], Vec::new()), None);
        let decision = &answer.data.decisions[0];
        assert_eq!(decision.rule, "placement.scored");
        assert!(decision.evidence["default__web-1"].starts_with("node-2: "));
        assert_eq!(decision.node.as_deref(), Some("node-leader"));
    }

    #[test]
    fn a_refusal_answer_reads_the_audit_log() {
        let details = crate::bun::decisions::Decision::new("deploy.refused.policy")
            .with("policies", "no-latest")
            .with("workloads", "web@default")
            .into_details();
        let record = AuditRecord {
            sequence: 9,
            timestamp: NOW - 120,
            kind: EventKind::Operation,
            severity: EventSeverity::Warning,
            action: "policy.denied".to_string(),
            principal: "token:ci".to_string(),
            principal_kind: crate::sesame::types::PrincipalKind::Human,
            app: Some("web".to_string()),
            namespace: Some("default".to_string()),
            node: Some("node-1".to_string()),
            source_address: None,
            details,
            message: "apply refused by policy: policy no-latest denies app default/web".to_string(),
        };
        let question = Question::Refusal {
            app: "web".to_string(),
            namespace: "default".to_string(),
        };
        let answer = decisions(&question, inputs(Vec::new(), vec![record]), None);
        let decision = &answer.data.decisions[0];
        assert_eq!(decision.rule, "deploy.refused.policy");
        assert_eq!(decision.principal.as_deref(), Some("token:ci"));
        assert_eq!(decision.evidence["policies"], "no-latest");
        assert_eq!(decision.reference, "audit node-1#9");
    }

    #[test]
    fn an_unreadable_audit_log_is_named_in_the_sources() {
        let mut inputs = inputs(vec![health_restart(1, NOW, "default__web-0")], Vec::new());
        inputs.audit = Err(RelishError::RequestTimeout);
        let answer = decisions(&restart_question(), inputs, None);
        assert_eq!(answer.data.decisions.len(), 1);
        assert_eq!(
            answer.data.sources[1].state,
            super::super::context::SectionState::Unknown
        );
    }

    #[test]
    fn decisions_are_newest_first_and_bounded() {
        let events = (0..30)
            .map(|index| health_restart(index, NOW - 1000 + index, "default__web-0"))
            .collect();
        let answer = decisions(&restart_question(), inputs(events, Vec::new()), None);
        assert_eq!(answer.data.decisions.len(), MAX_DECISIONS);
        assert_eq!(answer.data.decisions[0].timestamp, NOW - 1000 + 29);
    }

    #[test]
    fn a_finding_id_and_a_decision_flag_dont_mix() {
        use clap::Parser;
        #[derive(Parser)]
        struct Cli {
            #[command(flatten)]
            args: ExplainArgs,
        }
        assert!(Cli::try_parse_from(["explain", "crashloop", "--restart", "web-0"]).is_err());
        assert!(Cli::try_parse_from(["explain", "--restart", "web-0", "--rules"]).is_err());
        let cli = Cli::try_parse_from(["explain", "--refusal", "web"]).unwrap();
        assert_eq!(
            Question::from_args(&cli.args).unwrap(),
            Some(Question::Refusal {
                app: "web".to_string(),
                namespace: "default".to_string()
            })
        );
    }

    /// What the scheduler holds for `app` in `default`.
    fn held(app: &str, wanted: u32, placed: u32) -> DesiredAppEvidence {
        DesiredAppEvidence {
            drain_waiting: Vec::new(),
            force_stopped_on: Vec::new(),
            moving_copies: Vec::new(),
            owner: None,
            app: app.to_string(),
            namespace: "default".to_string(),
            desired_replicas: wanted,
            scheduled_replicas: placed,
            placements: (placed > 0)
                .then(|| ("node-1".to_string(), placed))
                .into_iter()
                .collect(),
            service_port: None,
            volume_held_on: Vec::new(),
            blocked: None,
            volume_home_problem: crate::cluster::home_problem::VolumeHomeProblem::None,
            unschedulable: (placed < wanted).then_some(
                crate::bun::diagnostics::ReportedShortfall {
                    placed,
                    wanted,
                    reason: crate::meat::types::UnplacedReason::NoRoom.into(),
                },
            ),
            rollout_failed: None,
            rollout_waiting_on: Vec::new(),
            volume_homes: Vec::new(),
            managed_volumes: Vec::new(),
            stopped: false,
            cpu_autoscale: None,
            standby: None,
            last_rehearsal: None,
        }
    }

    /// #3485: `why` says what a replica without a placement waits for, in the
    /// words everything else uses.
    #[test]
    fn a_replica_waiting_for_its_volumes_node_says_why_it_has_no_placement() {
        use crate::cluster::home_problem::{HomeProblem, HomeProblemCode, VolumeHomeProblem};
        let reason = |problem, placed| {
            let app = DesiredAppEvidence {
                volume_home_problem: problem,
                unschedulable: None,
                ..held("db", 1, placed)
            };
            AppPlacement::default()
                .with_scheduler(&app, &BTreeMap::new())
                .unplaced_reason
        };
        for code in [
            HomeProblemCode::Away,
            HomeProblemCode::LabelsUnheard,
            HomeProblemCode::LabelsDiffer,
            HomeProblemCode::Unreported,
            HomeProblemCode::NotReady,
            HomeProblemCode::Cordoned,
            HomeProblemCode::NoRoom,
            HomeProblemCode::Other("disk_failing".to_string()),
        ] {
            let problem = HomeProblem::new(0, "node-2", code);
            let words = problem.describe();
            assert_eq!(reason(VolumeHomeProblem::Problem(problem), 0), Some(words));
        }
        let doubt = reason(VolumeHomeProblem::Unknown, 0).unwrap();
        assert!(doubt.contains("can't say yet"), "{doubt}");
        assert_eq!(reason(VolumeHomeProblem::Unknown, 1), None);
        assert_eq!(reason(VolumeHomeProblem::None, 0), None);
    }

    /// The leader's records for `reports`: one replica placed on node-1,
    /// then the other two found no room.
    fn reports_records() -> Vec<ClusterEvent> {
        let placed = crate::bun::decisions::Decision::new("placement.scored")
            .with("wanted", 3)
            .with("kept", 0)
            .with(
                "default__reports-0",
                "node-1: 0 of its replicas there, score 61 (fit 40, labels 100, image 0, \
                 uptime 100); 1 nodes passed the filter; no runner-up",
            );
        let short = crate::bun::decisions::Decision::new("placement.short")
            .with("reason", "no_room")
            .with("placed", 1)
            .with("wanted", 3);
        let mut events = vec![
            event(
                1,
                NOW - 60,
                EventKind::Placement,
                "placed default/reports: default__reports-0 on node-1",
                placed.into_details(),
            ),
            event(
                2,
                NOW - 59,
                EventKind::Placement,
                "default/reports is short: placed 1 of 3 replicas: no node has room",
                short.into_details(),
            ),
        ];
        for event in &mut events {
            event.app = Some("reports".to_string());
            event.node = Some("node-leader".to_string());
        }
        events
    }

    #[test]
    fn placement_takes_an_instance_or_an_app() {
        assert_eq!(
            Question::placement("web-0", "default").unwrap(),
            Question::Placement(Instance::parse("web-0", "default").unwrap())
        );
        assert_eq!(
            Question::placement("reports", "shop").unwrap(),
            Question::AppPlacement {
                app: "reports".to_string(),
                namespace: "shop".to_string()
            }
        );
        for bad in ["default__reports", "Not An App!"] {
            let error = Question::placement(bad, "default").unwrap_err();
            assert_eq!(error.code, ErrorCode::Usage, "{bad}");
        }
    }

    #[test]
    fn an_app_placement_answers_for_every_replica_with_the_shortfall() {
        let question = Question::placement("reports", "default").unwrap();
        let scheduler = [held("reports", 3, 1)];
        let answer = placement(
            &resolve(question, &scheduler),
            Ok(&scheduler[..]),
            &BTreeMap::new(),
            inputs(reports_records(), Vec::new()),
            None,
        )
        .unwrap();
        let data = &answer.data;
        let rules: Vec<&str> = data.decisions.iter().map(|d| d.rule.as_str()).collect();
        assert_eq!(rules, ["placement.short", "placement.scored"]);
        assert_eq!(data.decisions[0].evidence["reason"], "no_room");
        let placement = data.placement.as_ref().unwrap();
        assert_eq!(placement.wanted, Some(3));
        assert_eq!(placement.placed, Some(1));
        assert_eq!(placement.nodes["node-1"], 1);
        assert_eq!(placement.unplaced_reason.as_deref(), Some("no_room"));
        assert_eq!(
            placement.replicas,
            [ReplicaPlacement {
                instance: "default__reports-0".to_string(),
                node: "node-1".to_string(),
                rule: "placement.scored".to_string(),
                timestamp: NOW - 60,
            }]
        );
        assert!(answer.warnings.is_empty(), "{:?}", answer.warnings);
        let value = render(answer);
        assert_eq!(value["ok"], true);
        assert_eq!(value["data"]["placement"]["unplaced_reason"], "no_room");
    }

    /// #2867: an app pinned to a node gossip calls dead is unknown there,
    /// as `relish apps` says, not short: the scheduler keeps its replica
    /// on the node because no other node has its labels, and that's the
    /// detail. Short beyond what the node holds, it still has a reason.
    #[test]
    fn an_app_placement_on_an_unreachable_node_is_unknown_not_short() {
        let question = Question::placement("ledger", "default").unwrap();
        let mut ledger = held("ledger", 1, 1);
        ledger.placements = BTreeMap::from([("node-3".to_string(), 1)]);
        ledger.unschedulable = Some(crate::bun::diagnostics::ReportedShortfall {
            placed: 0,
            wanted: 1,
            reason: crate::meat::types::UnplacedReason::NoLabelMatch.into(),
        });
        let unreachable = BTreeMap::from([("node-3".to_string(), Some(1_800_000_000_000))]);
        let scheduler = [ledger.clone()];
        let answer = placement(
            &resolve(question.clone(), &scheduler),
            Ok(&scheduler[..]),
            &unreachable,
            inputs(Vec::new(), Vec::new()),
            None,
        )
        .unwrap();
        let placement_now = answer.data.placement.as_ref().unwrap();
        assert_eq!(placement_now.unplaced_reason, None);
        assert_eq!(
            placement_now.unknown.as_deref(),
            Some(
                "1 replica on node-3, state unknown since 2027-01-15T08:00:00Z (node \
                 unreachable); can't move it elsewhere: no ready node has its required labels"
            )
        );
        assert_eq!(
            placement_now.cannot_move_reason.as_deref(),
            Some("no_label_match")
        );
        let value = render(answer);
        assert_eq!(value["data"]["placement"]["unseen"][0]["node"], "node-3");
        assert!(value["data"]["placement"]["unplaced_reason"].is_null());

        ledger.desired_replicas = 2;
        ledger.unschedulable = Some(crate::bun::diagnostics::ReportedShortfall {
            placed: 0,
            wanted: 2,
            reason: crate::meat::types::UnplacedReason::NoLabelMatch.into(),
        });
        let scheduler = [ledger];
        let answer = placement(
            &resolve(question, &scheduler),
            Ok(&scheduler[..]),
            &unreachable,
            inputs(Vec::new(), Vec::new()),
            None,
        )
        .unwrap();
        let short = answer.data.placement.unwrap();
        assert_eq!(short.unplaced_reason.as_deref(), Some("no_label_match"));
        assert_eq!(short.unknown, None);
        assert_eq!(short.unseen.len(), 1, "the node is still named");
    }

    #[test]
    fn an_instance_answer_has_no_app_placement() {
        let question = Question::placement("reports-0", "default").unwrap();
        let scheduler = [held("reports", 3, 1)];
        let answer = placement(
            &resolve(question, &scheduler),
            Ok(&scheduler[..]),
            &BTreeMap::new(),
            inputs(reports_records(), Vec::new()),
            None,
        )
        .unwrap();
        assert!(answer.data.placement.is_none());
        assert!(render(answer)["data"].get("placement").is_none());
    }

    #[test]
    fn an_app_whose_name_ends_in_a_number_is_asked_about_as_an_app() {
        let question = Question::placement("worker-2", "default").unwrap();
        assert!(matches!(question, Question::Placement(_)));
        let scheduler = [held("worker-2", 2, 2)];
        let answer = placement(
            &resolve(question, &scheduler),
            Ok(&scheduler[..]),
            &BTreeMap::new(),
            inputs(Vec::new(), Vec::new()),
            None,
        )
        .unwrap();
        let placement = answer.data.placement.unwrap();
        assert_eq!(placement.wanted, Some(2));
        assert_eq!(placement.unplaced_reason, None);
    }

    #[test]
    fn an_unknown_app_is_not_found() {
        let question = Question::placement("nosuch", "default").unwrap();
        let scheduler = [held("reports", 3, 1)];
        let error = placement(
            &question,
            Ok(&scheduler[..]),
            &BTreeMap::new(),
            inputs(Vec::new(), Vec::new()),
            None,
        )
        .unwrap_err();
        assert_eq!(error.code, ErrorCode::NotFound);
        assert!(error.message.contains("nosuch"), "{}", error.message);
    }

    #[test]
    fn without_the_scheduler_an_app_placement_comes_from_the_records() {
        let question = Question::placement("reports", "default").unwrap();
        let unread = RelishError::RequestTimeout;
        let answer = placement(
            &question,
            Err(&unread),
            &BTreeMap::new(),
            inputs(reports_records(), Vec::new()),
            None,
        )
        .unwrap();
        let placement = answer.data.placement.as_ref().unwrap();
        assert_eq!(placement.wanted, None);
        assert_eq!(placement.replicas.len(), 1);
        assert!(
            answer.warnings[0].starts_with("/data/placement: the scheduler's view"),
            "{:?}",
            answer.warnings
        );
    }

    // The next tests read the real source bundle: they keep the catalogue,
    // the code that records each rule and the manual in step.

    fn real_bundle() -> Bundle {
        Bundle::load().expect("the source bundle")
    }

    #[test]
    fn every_rule_is_decided_in_one_function() {
        let bundle = real_bundle();
        for rule in RULES {
            let sites = rule_sites(&bundle, rule.id);
            assert!(!sites.is_empty(), "nothing records {}", rule.id);
            let functions: std::collections::BTreeSet<(&str, Option<&str>)> = sites
                .iter()
                .map(|site| (site.path.as_str(), site.function.as_deref()))
                .collect();
            assert_eq!(functions.len(), 1, "{} is decided in {sites:?}", rule.id);
        }
    }

    #[test]
    fn every_rule_the_code_records_is_in_the_catalogue() {
        let bundle = real_bundle();
        let mut recorded = std::collections::BTreeSet::new();
        for (path, text) in bundle.texts() {
            if !is_production_source(path) {
                continue;
            }
            for line in production_lines(text) {
                for literal in line.split('"').skip(1).step_by(2) {
                    // `health.` is also how config fields are named
                    // (`health.path`), so only the node's code counts.
                    let health_rule =
                        literal.starts_with("health.") && path.starts_with("src/bun/");
                    let rule_like = (health_rule
                        || ["placement.", "restart.", "deploy.refused."]
                            .iter()
                            .any(|prefix| literal.starts_with(prefix)))
                        && literal
                            .chars()
                            .all(|c| c.is_ascii_lowercase() || c == '.' || c == '_');
                    if rule_like {
                        recorded.insert(literal.to_string());
                    }
                }
            }
        }
        assert!(recorded.len() >= RULES.len(), "the scan found {recorded:?}");
        for id in recorded {
            assert!(
                decisions::rule(&id).is_some(),
                "{id} isn't in the catalogue"
            );
        }
    }

    #[test]
    fn every_rule_is_in_the_manual() {
        let bundle = real_bundle();
        for rule in RULES {
            assert!(
                manual_pointer(&bundle, rule.id).is_some(),
                "docs/manual doesn't mention `{}`",
                rule.id
            );
        }
    }

    #[test]
    fn rules_lists_every_rule_with_its_evidence() {
        let answer = rules(None);
        let ids: Vec<&str> = answer
            .data
            .rules
            .iter()
            .map(|rule| rule.id.as_str())
            .collect();
        let all: Vec<&str> = RULES.iter().map(|rule| rule.id).collect();
        assert_eq!(ids, all);
        assert!(
            answer
                .data
                .rules
                .iter()
                .all(|rule| !rule.evidence.is_empty())
        );
    }
}
