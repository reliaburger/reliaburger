/// Apply plan generation.
///
/// Takes a parsed `Config` and produces a plan showing what would be deployed.
/// When current state is available (fetched from a live agent), the plan
/// diffs against it: creates, updates, unchanged resources, and resources
/// that are running but absent from this config. There is deliberately no
/// "destroy" action — `relish apply` is additive; removal is `relish stop`
/// (or a GitOps diff), so a plan claiming apply would destroy something
/// would be a lie.
use std::collections::BTreeSet;
use std::fmt;

use serde::Serialize;

use crate::config::Config;

/// What action will be taken on a resource.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanAction {
    Create,
    Update,
    /// Running on the cluster but absent from this config. Apply leaves it
    /// untouched; `relish stop` removes it.
    NotInConfig,
    Unchanged,
    /// The live endpoint lacks complete desired-spec evidence.
    Unknown,
    /// A controller owns the app and this config doesn't declare that
    /// owner, so apply leaves it as it is (#1125, #1322).
    OwnedSkipped,
}

impl fmt::Display for PlanAction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PlanAction::Create => write!(f, "+"),
            PlanAction::Update => write!(f, "~"),
            PlanAction::NotInConfig => write!(f, "*"),
            PlanAction::Unchanged => write!(f, " "),
            PlanAction::Unknown => write!(f, "?"),
            PlanAction::OwnedSkipped => write!(f, "!"),
        }
    }
}

impl Serialize for PlanAction {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            PlanAction::Create => serializer.serialize_str("create"),
            PlanAction::Update => serializer.serialize_str("update"),
            PlanAction::NotInConfig => serializer.serialize_str("not_in_config"),
            PlanAction::Unchanged => serializer.serialize_str("unchanged"),
            PlanAction::Unknown => serializer.serialize_str("unknown"),
            PlanAction::OwnedSkipped => serializer.serialize_str("owned_skipped"),
        }
    }
}

/// A single resource in the apply plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PlanEntry {
    /// Resource identifier, e.g. "app.web" or "job.db-migrate".
    pub resource: String,
    /// Action to take.
    pub action: PlanAction,
    /// Key-value summary fields describing the resource.
    pub summary: Vec<(String, String)>,
}

/// The complete apply plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ApplyPlan {
    pub entries: Vec<PlanEntry>,
    /// What the policies said about this config's apps (#1117): the
    /// cluster's policies when one answered, with the config's own
    /// replacing any of the same name.
    #[serde(skip_serializing_if = "PolicyPlan::is_empty")]
    pub policy: PolicyPlan,
    pub to_create: usize,
    pub to_update: usize,
    /// Resources running on the cluster but absent from this config —
    /// informational; apply does not remove them.
    pub not_in_config: usize,
    pub unchanged: usize,
    /// Resources with incomplete live evidence.
    pub unknown: usize,
    /// Apps a controller owns, which apply will skip.
    pub owned_skipped: usize,
    /// Whether any live state was available for comparison.
    pub comparison_available: bool,
}

/// Snapshot of a currently deployed resource for diffing.
///
/// Fetched from `GET /v1/apps`. A complete fingerprint proves equality;
/// image-only evidence can prove an image change but cannot prove equality.
#[derive(Debug, Clone)]
pub struct CurrentResource {
    /// Resource identifier matching the plan format, e.g. "app.web".
    pub resource: String,
    /// Current image, if applicable.
    pub image: Option<String>,
    /// Complete effective desired-spec fingerprint, when known.
    pub fingerprint: Option<String>,
    /// The controller that owns this app, if one does.
    pub owner: Option<String>,
}

/// The policy section of a plan: one line per filled field, per denial
/// and per warning.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct PolicyPlan {
    /// Fields a policy default would fill in, as `policy … fills … on
    /// app …` (#1118).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub filled: Vec<String>,
    /// Policies that would refuse the apply, as `policy … denies app …`.
    pub denials: Vec<String>,
    /// Policies that would only warn.
    pub warnings: Vec<String>,
    /// `audit` policies that would record a finding (#1119).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub audits: Vec<String>,
}

impl PolicyPlan {
    /// Whether the policies said nothing.
    pub fn is_empty(&self) -> bool {
        self.filled.is_empty()
            && self.denials.is_empty()
            && self.warnings.is_empty()
            && self.audits.is_empty()
    }

    /// The plan section for `evaluation`.
    pub fn from_evaluation(evaluation: &crate::policy::Evaluation) -> Self {
        let verdict = &evaluation.verdict;
        PolicyPlan {
            filled: evaluation.filled.iter().map(ToString::to_string).collect(),
            denials: verdict.denials.iter().map(ToString::to_string).collect(),
            warnings: verdict.warnings.iter().map(ToString::to_string).collect(),
            audits: verdict.audits.iter().map(ToString::to_string).collect(),
        }
    }
}

/// Generate an apply plan from a parsed config.
///
/// Without a live comparison, creates are an explicit offline assumption.
/// Live entries require full specification evidence to report unchanged.
pub fn generate_plan(config: &Config, current: Option<&[CurrentResource]>) -> ApplyPlan {
    let mut entries = Vec::new();
    let mut desired_resources = BTreeSet::new();

    // Build a lookup of current resources
    let current_map: std::collections::HashMap<&str, &CurrentResource> = current
        .unwrap_or(&[])
        .iter()
        .map(|r| (r.resource.as_str(), r))
        .collect();

    // Apps
    for (name, app) in &config.app {
        let resource_key = crate::config::fingerprint::app_resource_key(
            name,
            app.namespace.as_deref().unwrap_or("default"),
        );
        desired_resources.insert(resource_key.clone());

        let mut summary = Vec::new();
        if let Some(ref image) = app.image {
            summary.push(("image".to_string(), image.clone()));
        }
        summary.push(("replicas".to_string(), app.replicas.to_string()));
        if let Some(port) = app.port {
            summary.push(("port".to_string(), port.to_string()));
        }
        if let Some(ref health) = app.health {
            // An HTTP check shows its path, any other its kind.
            let probe = health
                .path
                .clone()
                .unwrap_or_else(|| health.protocol.to_string());
            summary.push(("health".to_string(), probe));
        }
        if let Some(ref memory) = app.memory {
            summary.push(("memory".to_string(), memory.to_memory_string()));
        }
        if let Some(ref cpu) = app.cpu {
            summary.push(("cpu".to_string(), cpu.to_cpu_string()));
        }
        if let Some(ref namespace) = app.namespace {
            summary.push(("namespace".to_string(), namespace.clone()));
        }
        if let Some(ref provenance) = app.provenance {
            summary.push(("from".to_string(), provenance.to_string()));
        }

        let action = match current_map.get(resource_key.as_str()) {
            None => PlanAction::Create,
            // The apply skips an owned app unless the config declares its
            // owner (`council::owner::judge_apply`), so a diff would mislead.
            Some(existing) if app.owner.is_none() && existing.owner.is_some() => {
                if let Some(owner) = &existing.owner {
                    summary.push(("owner".to_string(), owner.clone()));
                }
                PlanAction::OwnedSkipped
            }
            Some(existing) => compare_spec(
                existing,
                crate::config::fingerprint::app_fingerprint(app),
                app.image.as_deref(),
            ),
        };

        entries.push(PlanEntry {
            resource: resource_key,
            action,
            summary,
        });
    }

    // Jobs
    for (name, job) in &config.job {
        let resource_key = crate::config::fingerprint::job_resource_key(
            name,
            job.namespace.as_deref().unwrap_or("default"),
        );
        desired_resources.insert(resource_key.clone());

        let mut summary = Vec::new();
        if let Some(ref image) = job.image {
            summary.push(("image".to_string(), image.clone()));
        }
        if let Some(ref command) = job.command {
            summary.push(("command".to_string(), command.join(" ")));
        }
        if let Some(ref schedule) = job.schedule {
            summary.push(("schedule".to_string(), schedule.clone()));
        }
        if let Some(ref provenance) = job.provenance {
            summary.push(("from".to_string(), provenance.to_string()));
        }

        let action = match current_map.get(resource_key.as_str()) {
            None => PlanAction::Create,
            Some(existing) => compare_spec(
                existing,
                crate::config::fingerprint::job_fingerprint(job),
                job.image.as_deref(),
            ),
        };

        entries.push(PlanEntry {
            resource: resource_key,
            action,
            summary,
        });
    }

    // Namespaces
    for (name, spec) in &config.namespace {
        let resource_key = format!("namespace.{name}");
        desired_resources.insert(resource_key.clone());

        let action = match current_map.get(resource_key.as_str()) {
            Some(existing) => compare_spec(
                existing,
                crate::config::fingerprint::spec_fingerprint(spec),
                None,
            ),
            None => PlanAction::Create,
        };

        entries.push(PlanEntry {
            resource: resource_key,
            action,
            summary: Vec::new(),
        });
    }

    // Permissions
    for (name, spec) in &config.permission {
        let resource_key = format!("permission.{name}");
        desired_resources.insert(resource_key.clone());

        let action = match current_map.get(resource_key.as_str()) {
            Some(existing) => compare_spec(
                existing,
                crate::config::fingerprint::spec_fingerprint(spec),
                None,
            ),
            None => PlanAction::Create,
        };

        entries.push(PlanEntry {
            resource: resource_key,
            action,
            summary: Vec::new(),
        });
    }

    // Policies
    for name in config.policy.keys() {
        let resource_key = format!("policy.{name}");
        desired_resources.insert(resource_key.clone());

        let action = match current_map.get(resource_key.as_str()) {
            Some(existing) => compare_spec(
                existing,
                crate::config::fingerprint::spec_fingerprint(&config.policy[name]),
                None,
            ),
            None => PlanAction::Create,
        };

        entries.push(PlanEntry {
            resource: resource_key,
            action,
            summary: vec![(
                "action".to_string(),
                config.policy[name].action.as_str().to_string(),
            )],
        });
    }

    // Resources in current state but absent from this config. Apply is
    // additive, so these are informational — not a promise of removal.
    if let Some(current_list) = current {
        for existing in current_list {
            if !desired_resources.contains(&existing.resource) {
                entries.push(PlanEntry {
                    resource: existing.resource.clone(),
                    action: PlanAction::NotInConfig,
                    summary: Vec::new(),
                });
            }
        }
    }

    let to_create = entries
        .iter()
        .filter(|e| e.action == PlanAction::Create)
        .count();
    let to_update = entries
        .iter()
        .filter(|e| e.action == PlanAction::Update)
        .count();
    let not_in_config = entries
        .iter()
        .filter(|e| e.action == PlanAction::NotInConfig)
        .count();
    let unchanged = entries
        .iter()
        .filter(|e| e.action == PlanAction::Unchanged)
        .count();

    let unknown = entries
        .iter()
        .filter(|entry| entry.action == PlanAction::Unknown)
        .count();
    let owned_skipped = entries
        .iter()
        .filter(|entry| entry.action == PlanAction::OwnedSkipped)
        .count();
    ApplyPlan {
        unknown,
        owned_skipped,
        comparison_available: current.is_some(),
        policy: PolicyPlan::default(),
        entries,
        to_create,
        to_update,
        not_in_config,
        unchanged,
    }
}

fn compare_spec(
    current: &CurrentResource,
    desired: Option<String>,
    desired_image: Option<&str>,
) -> PlanAction {
    match (&current.fingerprint, desired) {
        (Some(actual), Some(desired)) if *actual == desired => PlanAction::Unchanged,
        (Some(_), Some(_)) => PlanAction::Update,
        _ if current.image.is_some() && current.image.as_deref() != desired_image => {
            PlanAction::Update
        }
        _ => PlanAction::Unknown,
    }
}

impl fmt::Display for ApplyPlan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.entries.is_empty() {
            writeln!(f, "Relish apply plan:")?;
            writeln!(f)?;
            write!(f, "Plan: 0 to create, 0 to update, 0 unchanged.")?;
            if !self.comparison_available {
                write!(
                    f,
                    "\nNo live comparison was available; creates are an offline assumption."
                )?;
            }
            return self.fmt_policy(f);
        }

        writeln!(f, "Relish apply plan:")?;

        for entry in &self.entries {
            // Skip unchanged entries in display to reduce noise
            if entry.action == PlanAction::Unchanged {
                continue;
            }
            writeln!(f)?;
            write!(f, "  {} {}", entry.action, entry.resource)?;
            if entry.action == PlanAction::OwnedSkipped {
                let owner = entry
                    .summary
                    .iter()
                    .find(|(key, _)| key == "owner")
                    .map_or("a controller", |(_, owner)| owner.as_str());
                write!(f, " (owned by '{owner}', skipped)")?;
            }
            writeln!(f)?;
            for (key, value) in &entry.summary {
                writeln!(f, "      {key:9} {value}")?;
            }
        }

        write!(
            f,
            "Plan: {} to create, {} to update, {} unchanged.",
            self.to_create, self.to_update, self.unchanged
        )?;
        if self.unknown > 0 {
            write!(
                f,
                "\n{} resource(s) have incomplete desired-spec evidence; change status is unknown.",
                self.unknown
            )?;
        }
        if !self.comparison_available {
            write!(
                f,
                "\nNo live comparison was available; creates are an offline assumption."
            )?;
        }
        if self.not_in_config > 0 {
            write!(
                f,
                "\n{} running resource(s) not in this config (apply leaves them; `relish stop` removes).",
                self.not_in_config
            )?;
        }
        if self.owned_skipped > 0 {
            write!(
                f,
                "\n{} app(s) owned by a controller; apply skips them (`relish release` hands one back).",
                self.owned_skipped
            )?;
        }
        self.fmt_policy(f)
    }
}

impl ApplyPlan {
    /// The policy section: every denial and warning, and whether the
    /// policies would refuse the apply.
    fn fmt_policy(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.policy.is_empty() {
            return Ok(());
        }
        write!(f, "\n\nPolicies:")?;
        for filled in &self.policy.filled {
            write!(f, "\n  FILL  {filled}")?;
        }
        for denial in &self.policy.denials {
            write!(f, "\n  DENY  {denial}")?;
        }
        for warning in &self.policy.warnings {
            write!(f, "\n  WARN  {warning}")?;
        }
        for audit in &self.policy.audits {
            write!(f, "\n  AUDIT {audit}")?;
        }
        if !self.policy.denials.is_empty() {
            write!(f, "\nThe cluster's policies would refuse this apply.")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_config(toml: &str) -> Config {
        Config::parse(toml).unwrap()
    }

    #[test]
    fn every_resource_family_compares_complete_specs() {
        let original = parse_config(
            r#"
[app.web]
image = "web:v1"
[job.migrate]
image = "web:v1"
[namespace.team]
cpu = "2000m"
[permission.reader]
actions = ["logs"]
apps = ["web"]
"#,
        );
        let current = [
            CurrentResource {
                resource: "app.web".into(),
                image: Some("web:v1".into()),
                fingerprint: crate::config::fingerprint::app_fingerprint(&original.app["web"]),
                owner: None,
            },
            CurrentResource {
                resource: "job.migrate".into(),
                image: Some("web:v1".into()),
                fingerprint: crate::config::fingerprint::job_fingerprint(&original.job["migrate"]),
                owner: None,
            },
            CurrentResource {
                resource: "namespace.team".into(),
                image: None,
                fingerprint: crate::config::fingerprint::spec_fingerprint(
                    &original.namespace["team"],
                ),
                owner: None,
            },
            CurrentResource {
                resource: "permission.reader".into(),
                image: None,
                fingerprint: crate::config::fingerprint::spec_fingerprint(
                    &original.permission["reader"],
                ),
                owner: None,
            },
        ];
        assert_eq!(generate_plan(&original, Some(&current)).unchanged, 4);
        let mut changed = original.clone();
        changed.app.get_mut("web").unwrap().port = Some(8080);
        changed.job.get_mut("migrate").unwrap().command = Some(vec!["migrate-v2".into()]);
        changed.namespace.get_mut("team").unwrap().cpu = Some("4000m".into());
        changed
            .permission
            .get_mut("reader")
            .unwrap()
            .actions
            .push("metrics".into());
        let plan = generate_plan(&changed, Some(&current));
        assert_eq!(plan.to_update, 4, "{plan:?}");
        assert_eq!(plan.unchanged, 0);
    }

    /// #1322: an app a controller owns, which this config doesn't claim, is
    /// one the apply will skip, so the plan says so instead of showing an
    /// update. Declaring the owner makes it an ordinary diff again.
    #[test]
    fn an_app_a_controller_owns_is_owned_and_skipped_not_updated() {
        let config = parse_config(
            r#"
[app.db]
image = "postgres:18"
namespace = "pg"
[app.web]
image = "web:v2"
"#,
        );
        let current = [
            CurrentResource {
                resource: "app.pg/db".into(),
                image: Some("postgres:17".into()),
                fingerprint: Some("theirs".into()),
                owner: Some("pg-failover".into()),
            },
            CurrentResource {
                resource: "app.web".into(),
                image: Some("web:v1".into()),
                fingerprint: Some("old".into()),
                owner: None,
            },
        ];
        let plan = generate_plan(&config, Some(&current));
        let action = |resource: &str| {
            plan.entries
                .iter()
                .find(|entry| entry.resource == resource)
                .unwrap()
                .action
        };
        assert_eq!(action("app.pg/db"), PlanAction::OwnedSkipped);
        assert_eq!(action("app.web"), PlanAction::Update);
        assert_eq!(plan.owned_skipped, 1);
        assert_eq!(plan.to_update, 1);

        let text = plan.to_string();
        assert!(text.contains("owned by 'pg-failover', skipped"), "{text}");
        assert!(text.contains("1 app(s) owned by a controller"), "{text}");
        let json = serde_json::to_value(&plan).unwrap();
        assert_eq!(json["entries"][0]["action"], "owned_skipped", "{json}");
        assert_eq!(json["owned_skipped"], 1);

        let mut claimed = config.clone();
        claimed.app.get_mut("db").unwrap().owner = Some("pg-failover".into());
        let plan = generate_plan(&claimed, Some(&current));
        assert_eq!(plan.owned_skipped, 0);
        assert_eq!(plan.to_update, 2, "{plan:?}");
    }

    /// #1117: the plan names every denial and warning, judged by the
    /// cluster's policies with the config's own replacing any of the same
    /// name, and says the apply would be refused.
    #[test]
    fn the_plan_names_policy_denials_and_warnings() {
        let committed = parse_config(
            r#"
[policy.prod-needs-limits]
match = "app.namespace == 'prod'"
deny = "!has(app.memory)"
message = "apps in prod need a memory limit"
"#,
        )
        .policy;
        let config = parse_config(
            r#"
[policy.no-latest]
deny = "app.image.endsWith(':latest')"
action = "warn"

[app.web]
image = "web:latest"
namespace = "prod"
"#,
        );
        let mut plan = generate_plan(&config, None);
        plan.policy = crate::relish::commands::plan_policies(&committed, &config);
        insta::assert_snapshot!(plan.to_string());
        let json = serde_json::to_value(&plan).unwrap();
        assert_eq!(json["policy"]["denials"].as_array().unwrap().len(), 1);
    }

    /// #1118: the plan shows each field a default would fill in, and the
    /// policy that fills it. The app itself is unchanged: the cluster
    /// answers with the fingerprint of the spec as declared, so filled
    /// fields aren't an update.
    #[test]
    fn the_plan_names_each_filled_field_and_its_policy() {
        let committed = parse_config(
            r#"
[policy.team-label]
match = "app.namespace == 'payments'"

[policy.team-label.default]
env.TEAM = "payments"
deploy.max_unavailable = 1
"#,
        )
        .policy;
        let config = parse_config(
            r#"
[app.web]
image = "web:v1"
namespace = "payments"
"#,
        );
        let current = [CurrentResource {
            resource: "app.payments/web".into(),
            image: Some("web:v1".into()),
            fingerprint: crate::config::fingerprint::app_fingerprint(&config.app["web"]),
            owner: None,
        }];
        let mut plan = generate_plan(&config, Some(&current));
        plan.policy = crate::relish::commands::plan_policies(&committed, &config);
        assert_eq!(plan.unchanged, 1, "{plan:?}");
        insta::assert_snapshot!(plan.to_string());
        let json = serde_json::to_value(&plan).unwrap();
        assert_eq!(json["policy"]["filled"].as_array().unwrap().len(), 2);
    }

    /// #1124: the plan shows what the templates expanded to, ordinary apps
    /// with the `use` that made each, and the policies judge those apps.
    /// Planned again against the cluster, the expanded app is unchanged.
    #[test]
    fn the_plan_shows_the_expanded_apps_and_where_they_came_from() {
        let manifest = r#"
[template.postgres]
params = { name = "string", size = "string", replicas = { type = "int", default = 1 } }
body = """
[app.${name}]
image = "postgres:17"
replicas = ${replicas}
[[app.${name}.volumes]]
path = "/var/lib/postgresql/data"
size = "${size}"
"""

[use.orders-db]
template = "postgres"
name = "orders-db"
size = "50Gi"

[use.users-db]
template = "postgres"
name = "users-db"
size = "5Gi"
replicas = 2

[app.web]
image = "web:v1"
"#;
        let config = crate::relish::manifest::parse(manifest).unwrap().config;
        let committed = parse_config(
            r#"
[policy.db-standby]
match = "has(app.provenance) && app.provenance.template == 'postgres'"
deny = "app.replicas < 2"
message = "a database needs a standby"
"#,
        )
        .policy;
        let mut plan = generate_plan(&config, None);
        plan.policy = crate::relish::commands::plan_policies(&committed, &config);
        insta::assert_snapshot!(plan.to_string());

        let current: Vec<CurrentResource> = config
            .app
            .iter()
            .map(|(name, app)| CurrentResource {
                resource: format!("app.{name}"),
                image: app.image.clone(),
                fingerprint: crate::config::fingerprint::app_fingerprint(app),
                owner: None,
            })
            .collect();
        let again = generate_plan(&config, Some(&current));
        assert_eq!((again.unchanged, again.to_update), (3, 0), "{again:?}");
    }

    #[test]
    fn a_plan_without_policy_findings_has_no_policy_section() {
        let plan = generate_plan(&parse_config("[app.web]\nimage = 'web:v1'\n"), None);
        assert!(!plan.to_string().contains("Policies:"));
        assert!(serde_json::to_value(&plan).unwrap().get("policy").is_none());
    }

    #[test]
    fn offline_and_partial_evidence_are_explicit_in_text_and_json() {
        let config = parse_config("[app.web]\nimage = 'web:v1'\n");
        let offline = generate_plan(&config, None);
        assert!(!offline.comparison_available);
        assert!(offline.to_string().contains("offline"));
        let partial = generate_plan(
            &config,
            Some(&[CurrentResource {
                resource: "app.web".into(),
                image: Some("web:v1".into()),
                fingerprint: None,
                owner: None,
            }]),
        );
        assert_eq!(partial.unknown, 1);
        assert_eq!(partial.unchanged, 0);
        let json = serde_json::to_value(&partial).unwrap();
        assert_eq!(json["entries"][0]["action"], "unknown");
        assert!(partial.to_string().contains("incomplete"));
    }

    #[test]
    fn image_only_evidence_cannot_prove_unchanged_workloads() {
        let config = parse_config(
            "[app.web]\nimage = \"web:v1\"\nreplicas = 9\nport = 9999\n[app.web.env]\nMODE = \"changed\"\n",
        );
        let current = [CurrentResource {
            resource: "app.web".into(),
            image: Some("web:v1".into()),
            fingerprint: None,
            owner: None,
        }];
        let plan = generate_plan(&config, Some(&current));
        assert_ne!(plan.entries[0].action, PlanAction::Unchanged);
    }

    #[test]
    fn namespaced_workloads_do_not_use_other_namespaces_evidence() {
        let config = parse_config("[app.web]\nimage = \"web:v1\"\nnamespace = \"prod\"\n");
        let current = [CurrentResource {
            resource: "app.web".into(),
            image: Some("web:v1".into()),
            fingerprint: None,
            owner: None,
        }];
        let plan = generate_plan(&config, Some(&current));
        assert_ne!(plan.entries[0].action, PlanAction::Unchanged);
    }

    #[test]
    fn empty_config_produces_empty_plan() {
        let plan = generate_plan(&Config::default(), None);
        assert!(plan.entries.is_empty());
        assert_eq!(plan.to_create, 0);
        assert_eq!(plan.to_update, 0);
        assert_eq!(plan.not_in_config, 0);
        assert_eq!(plan.unchanged, 0);
    }

    #[test]
    fn single_app_produces_one_create_entry() {
        let config = parse_config(
            r#"
            [app.web]
            image = "myapp:v1"
        "#,
        );
        let plan = generate_plan(&config, None);
        assert_eq!(plan.entries.len(), 1);
        assert_eq!(plan.entries[0].resource, "app.web");
        assert_eq!(plan.entries[0].action, PlanAction::Create);
        assert_eq!(plan.to_create, 1);
    }

    #[test]
    fn app_summary_includes_image() {
        let config = parse_config(
            r#"
            [app.web]
            image = "myapp:v1.4.2"
        "#,
        );
        let plan = generate_plan(&config, None);
        let entry = &plan.entries[0];
        assert!(
            entry
                .summary
                .contains(&("image".to_string(), "myapp:v1.4.2".to_string())),
            "summary should contain image, got: {:?}",
            entry.summary
        );
    }

    #[test]
    fn app_summary_includes_replicas_port_health() {
        let config = parse_config(
            r#"
            [app.web]
            image = "myapp:v1"
            replicas = 3
            port = 8080

            [app.web.health]
            path = "/healthz"
        "#,
        );
        let plan = generate_plan(&config, None);
        let summary = &plan.entries[0].summary;
        assert!(summary.contains(&("replicas".to_string(), "3".to_string())));
        assert!(summary.contains(&("port".to_string(), "8080".to_string())));
        assert!(summary.contains(&("health".to_string(), "/healthz".to_string())));
    }

    #[test]
    fn multiple_apps_ordered_alphabetically() {
        let config = parse_config(
            r#"
            [app.zebra]
            image = "z:v1"
            [app.alpha]
            image = "a:v1"
        "#,
        );
        let plan = generate_plan(&config, None);
        assert_eq!(plan.entries.len(), 2);
        // BTreeMap orders alphabetically
        assert_eq!(plan.entries[0].resource, "app.alpha");
        assert_eq!(plan.entries[1].resource, "app.zebra");
    }

    #[test]
    fn job_included_with_command_and_schedule() {
        let config = parse_config(
            r#"
            [job.db-migrate]
            image = "myapp:v1"
            command = ["npm", "run", "migrate"]

            [job.cleanup]
            image = "cleanup:latest"
            schedule = "0 3 * * *"
        "#,
        );
        let plan = generate_plan(&config, None);
        assert_eq!(plan.entries.len(), 2);

        let migrate = plan
            .entries
            .iter()
            .find(|e| e.resource == "job.db-migrate")
            .unwrap();
        assert!(
            migrate
                .summary
                .contains(&("command".to_string(), "npm run migrate".to_string()))
        );

        let cleanup = plan
            .entries
            .iter()
            .find(|e| e.resource == "job.cleanup")
            .unwrap();
        assert!(
            cleanup
                .summary
                .contains(&("schedule".to_string(), "0 3 * * *".to_string()))
        );
    }

    #[test]
    fn namespace_included() {
        let config = parse_config(
            r#"
            [namespace.backend]
            cpu = "8000m"
        "#,
        );
        let plan = generate_plan(&config, None);
        assert_eq!(plan.entries.len(), 1);
        assert_eq!(plan.entries[0].resource, "namespace.backend");
        assert_eq!(plan.entries[0].action, PlanAction::Create);
    }

    #[test]
    fn permission_included() {
        let config = parse_config(
            r#"
            [permission.deployer]
            actions = ["deploy"]
            apps = ["web"]
        "#,
        );
        let plan = generate_plan(&config, None);
        assert_eq!(plan.entries.len(), 1);
        assert_eq!(plan.entries[0].resource, "permission.deployer");
    }

    #[test]
    fn whitepaper_example_correct_count() {
        let config = parse_config(
            r#"
            [app.web]
            image = "myapp:v1.4.2"
            replicas = 3
            port = 8080

            [app.web.health]
            path = "/healthz"

            [app.redis]
            image = "redis:7-alpine"
            port = 6379

            [job.db-migrate]
            image = "myapp:v1.4.2"
            command = ["npm", "run", "migrate"]

            [job.cleanup]
            image = "cleanup:latest"
            schedule = "0 3 * * *"

            [namespace.team-backend]
            cpu = "8000m"
            memory = "16Gi"

            [permission.deployer]
            actions = ["deploy", "scale"]
            apps = ["web", "api"]
        "#,
        );
        let plan = generate_plan(&config, None);
        // 2 apps + 2 jobs + 1 namespace + 1 permission = 6
        assert_eq!(plan.to_create, 6);
        assert_eq!(plan.entries.len(), 6);
    }

    #[test]
    fn display_uses_plus_prefix() {
        let config = parse_config(
            r#"
            [app.web]
            image = "myapp:v1"
        "#,
        );
        let plan = generate_plan(&config, None);
        let output = plan.to_string();
        assert!(output.contains("+ app.web"), "got:\n{output}");
    }

    #[test]
    fn display_shows_summary_fields() {
        let config = parse_config(
            r#"
            [app.web]
            image = "myapp:v1.4.2"
            replicas = 3
            port = 8080

            [app.web.health]
            path = "/healthz"
        "#,
        );
        let plan = generate_plan(&config, None);
        let output = plan.to_string();
        assert!(output.contains("image"), "got:\n{output}");
        assert!(output.contains("myapp:v1.4.2"), "got:\n{output}");
        assert!(output.contains("replicas"), "got:\n{output}");
        assert!(output.contains("/healthz"), "got:\n{output}");
    }

    #[test]
    fn display_shows_plan_summary_line() {
        let config = parse_config(
            r#"
            [app.web]
            image = "myapp:v1"
            [app.api]
            image = "api:v1"
        "#,
        );
        let plan = generate_plan(&config, None);
        let output = plan.to_string();
        assert!(
            output.contains("Plan: 2 to create, 0 to update, 0 unchanged."),
            "got:\n{output}"
        );
    }

    #[test]
    fn empty_plan_display() {
        let plan = generate_plan(&Config::default(), None);
        let output = plan.to_string();
        assert!(output.contains("Relish apply plan:"), "got:\n{output}");
        assert!(
            output.contains("Plan: 0 to create, 0 to update, 0 unchanged."),
            "got:\n{output}"
        );
    }

    #[test]
    fn plan_serialises_to_json() {
        let config = parse_config(
            r#"
            [app.web]
            image = "myapp:v1"
        "#,
        );
        let plan = generate_plan(&config, None);
        let json = serde_json::to_string(&plan).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["entries"][0]["action"], "create");
        assert_eq!(parsed["entries"][0]["resource"], "app.web");
        assert_eq!(parsed["to_create"], 1);
    }

    #[test]
    fn app_summary_includes_memory_and_cpu() {
        let config = parse_config(
            r#"
            [app.web]
            image = "myapp:v1"
            memory = "128Mi-512Mi"
            cpu = "100m-500m"
        "#,
        );
        let plan = generate_plan(&config, None);
        let summary = &plan.entries[0].summary;
        assert!(summary.iter().any(|(k, _)| k == "memory"));
        assert!(summary.iter().any(|(k, v)| k == "cpu" && v == "100m-500m"));
    }

    // -- Diff-based plan tests ------------------------------------------------

    #[test]
    fn update_detected_when_image_changes() {
        let config = parse_config(
            r#"
            [app.web]
            image = "myapp:v2"
        "#,
        );
        let current = vec![CurrentResource {
            resource: "app.web".to_string(),
            image: Some("myapp:v1".to_string()),
            fingerprint: None,
            owner: None,
        }];
        let plan = generate_plan(&config, Some(&current));
        assert_eq!(plan.entries[0].action, PlanAction::Update);
        assert_eq!(plan.to_update, 1);
        assert_eq!(plan.to_create, 0);
    }

    #[test]
    fn unchanged_when_spec_identical() {
        let config = parse_config(
            r#"
            [app.web]
            image = "myapp:v1"
        "#,
        );
        let current = vec![CurrentResource {
            resource: "app.web".to_string(),
            image: Some("myapp:v1".to_string()),
            fingerprint: crate::config::fingerprint::app_fingerprint(&config.app["web"]),
            owner: None,
        }];
        let plan = generate_plan(&config, Some(&current));
        assert_eq!(plan.entries[0].action, PlanAction::Unchanged);
        assert_eq!(plan.unchanged, 1);
        assert_eq!(plan.to_create, 0);
    }

    #[test]
    fn running_app_absent_from_config_is_reported_not_destroyed() {
        let config = parse_config(
            r#"
            [app.web]
            image = "myapp:v1"
        "#,
        );
        let current = vec![
            CurrentResource {
                resource: "app.web".to_string(),
                image: Some("myapp:v1".to_string()),
                fingerprint: None,
                owner: None,
            },
            CurrentResource {
                resource: "app.old-service".to_string(),
                image: Some("old:v3".to_string()),
                fingerprint: None,
                owner: None,
            },
        ];
        let plan = generate_plan(&config, Some(&current));
        let extra = plan
            .entries
            .iter()
            .find(|e| e.action == PlanAction::NotInConfig);
        assert!(extra.is_some());
        assert_eq!(extra.unwrap().resource, "app.old-service");
        assert_eq!(plan.not_in_config, 1);
    }

    #[test]
    fn mixed_plan_with_create_update_absent_unchanged() {
        let config = parse_config(
            r#"
            [app.web]
            image = "myapp:v2"
            [app.api]
            image = "api:v1"
            [app.new-service]
            image = "new:v1"
        "#,
        );
        let current = vec![
            CurrentResource {
                resource: "app.web".to_string(),
                image: Some("myapp:v1".to_string()),
                fingerprint: None,
                owner: None,
            },
            CurrentResource {
                resource: "app.api".to_string(),
                image: Some("api:v1".to_string()),
                fingerprint: crate::config::fingerprint::app_fingerprint(&config.app["api"]),
                owner: None,
            },
            CurrentResource {
                resource: "app.removed".to_string(),
                image: Some("old:v1".to_string()),
                fingerprint: None,
                owner: None,
            },
        ];
        let plan = generate_plan(&config, Some(&current));

        assert_eq!(plan.to_create, 1); // new-service
        assert_eq!(plan.to_update, 1); // web (v1→v2)
        assert_eq!(plan.not_in_config, 1); // removed
        assert_eq!(plan.unchanged, 1); // api
    }

    #[test]
    fn display_uses_tilde_for_update() {
        let config = parse_config(
            r#"
            [app.web]
            image = "myapp:v2"
        "#,
        );
        let current = vec![CurrentResource {
            resource: "app.web".to_string(),
            image: Some("myapp:v1".to_string()),
            fingerprint: None,
            owner: None,
        }];
        let plan = generate_plan(&config, Some(&current));
        let output = plan.to_string();
        assert!(output.contains("~ app.web"), "got:\n{output}");
    }

    #[test]
    fn display_marks_not_in_config_and_never_claims_destroy() {
        let config = Config::default();
        let current = vec![CurrentResource {
            resource: "app.old".to_string(),
            image: Some("old:v1".to_string()),
            fingerprint: None,
            owner: None,
        }];
        let plan = generate_plan(&config, Some(&current));
        let output = plan.to_string();
        assert!(output.contains("* app.old"), "got:\n{output}");
        // Apply is additive — the plan must not promise a removal.
        assert!(!output.contains("destroy"), "got:\n{output}");
        assert!(
            output.contains("apply leaves them; `relish stop` removes"),
            "got:\n{output}"
        );
    }

    #[test]
    fn display_hides_unchanged_entries() {
        let config = parse_config(
            r#"
            [app.web]
            image = "myapp:v1"
        "#,
        );
        let current = vec![CurrentResource {
            resource: "app.web".to_string(),
            image: Some("myapp:v1".to_string()),
            fingerprint: crate::config::fingerprint::app_fingerprint(&config.app["web"]),
            owner: None,
        }];
        let plan = generate_plan(&config, Some(&current));
        let output = plan.to_string();
        // Unchanged entries should not appear in the display
        assert!(
            !output.contains("app.web"),
            "unchanged should be hidden, got:\n{output}"
        );
    }
}
