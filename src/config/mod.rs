/// Configuration parsing for Reliaburger.
///
/// Two independent configuration files:
/// - **Workload config** (`Config`): defines apps, jobs, namespaces, permissions
/// - **Node config** (`NodeConfig`): defines per-node settings like storage paths,
///   resource reservations, and cluster membership
///
/// Both parse from TOML and validate in a separate pass.
pub mod app;
pub mod build;
pub(crate) mod defaults;
pub mod env_change;
pub mod error;
pub mod fingerprint;
pub(crate) mod health_lint;
pub mod job;
pub mod namespace;
pub mod node;
pub mod permission;
pub mod policy;
pub mod process_workloads;
pub mod template;
pub mod types;
pub(crate) mod validate;
pub(crate) use validate::{valid_workload_label, validate_app_spec};

use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};

pub use app::AppSpec;
pub use error::ConfigError;
pub use job::JobSpec;
pub use namespace::NamespaceSpec;
pub use node::NodeConfig;
pub use permission::{PermissionAction, PermissionSpec};
pub use policy::{PolicyAction, PolicySpec, PolicyTarget};
pub use template::{Provenance, TemplateError, TemplateSpec, UseSpec};
pub use types::{ConfigFileSpec, EnvValue, MAX_REPLICAS, Replicas, ResourceRange, VolumeSpec};

/// Top-level workload configuration.
///
/// Parsed from a TOML file containing `[app.*]`, `[job.*]`,
/// `[namespace.*]`, `[permission.*]`, `[policy.*]`, `[template.*]` and
/// `[use.*]` tables. Templates and uses only live until the config is
/// expanded ([`Config::expand_templates`]); nothing past the compiler sees
/// them.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// App definitions keyed by name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub app: BTreeMap<String, AppSpec>,
    /// Job definitions keyed by name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub job: BTreeMap<String, JobSpec>,
    /// Namespace definitions keyed by name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub namespace: BTreeMap<String, NamespaceSpec>,
    /// Permission definitions keyed by name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub permission: BTreeMap<String, PermissionSpec>,
    /// Policy definitions keyed by name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub policy: BTreeMap<String, PolicySpec>,
    /// Build job definitions keyed by name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub build: BTreeMap<String, build::BuildSpec>,
    /// Template definitions keyed by name (#1124).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub template: BTreeMap<String, TemplateSpec>,
    /// Template instances keyed by name. `use` is a Rust keyword, so the
    /// field has another name.
    #[serde(rename = "use", default, skip_serializing_if = "BTreeMap::is_empty")]
    pub uses: BTreeMap<String, UseSpec>,
    /// Failover addresses keyed by name (#2109): a cluster address that one
    /// ingress node holds at a time.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub address: BTreeMap<String, crate::address::AddressSpec>,
}

impl Config {
    /// Parse workload configuration from a TOML string.
    ///
    /// Parsing checks the TOML shape; call [`Self::validate`] to check workload
    /// semantics before deployment. Neither step contacts a node.
    ///
    /// ```
    /// use reliaburger::config::Config;
    ///
    /// let config = Config::parse(r#"
    ///     [app.web]
    ///     image = "nginx:stable"
    ///     replicas = 2
    ///     port = 8080
    /// "#).expect("valid TOML");
    /// config.validate().expect("valid workload configuration");
    /// assert_eq!(config.app["web"].image.as_deref(), Some("nginx:stable"));
    ///
    /// // Unknown keys fail instead of silently selecting a default.
    /// assert!(Config::parse("[app.web]\nimage = 'nginx'\nreplcias = 2").is_err());
    /// ```
    pub fn parse(toml: &str) -> Result<Self, ConfigError> {
        Ok(toml::from_str(toml)?)
    }

    /// Parse workload configuration from a file.
    pub fn from_file(path: &Path) -> Result<Self, ConfigError> {
        let content = std::fs::read_to_string(path).map_err(|source| ConfigError::ReadFile {
            path: path.to_path_buf(),
            cause: source,
        })?;
        Self::parse(&content)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_config_empty_file() {
        let config = Config::parse("").unwrap();
        assert!(config.app.is_empty());
        assert!(config.job.is_empty());
        assert!(config.namespace.is_empty());
        assert!(config.permission.is_empty());
    }

    /// Phase 16: a mistyped field inside an app is a loud error, not a silent
    /// no-op. Before `deny_unknown_fields`, `replcias` (typo) parsed and the
    /// app quietly kept the default replica count.
    #[test]
    fn parse_config_rejects_unknown_app_field() {
        let error = Config::parse(
            r#"
            [app.web]
            image = "nginx"
            replcias = 3
        "#,
        )
        .unwrap_err();
        assert!(
            error.to_string().contains("replcias"),
            "error should name the unknown field, got: {error}"
        );
    }

    /// Phase 16: a mistyped top-level table (here `permision`) no longer
    /// vanishes — the whole class of silent misconfiguration now fails parsing.
    #[test]
    fn parse_config_rejects_unknown_top_level_table() {
        let error = Config::parse(
            r#"
            [permision.deployer]
            actions = ["deploy"]
        "#,
        )
        .unwrap_err();
        assert!(
            error.to_string().contains("permision"),
            "error should name the unknown table, got: {error}"
        );
    }

    /// Nothing runs a check yet, so a manifest that asks for one is refused:
    /// accepted, it would look like a change that had been checked. This goes
    /// when the leader's loop runs checks.
    #[test]
    fn parse_config_refuses_a_check_until_something_runs_it() {
        let error = Config::parse(
            r#"
            [app.web]
            image = "web:v8"

            [check.web]
            app = "web"
            restarts = 0
            for = "5m"
        "#,
        )
        .unwrap_err()
        .to_string();
        assert!(
            error.contains("unknown field `check`") && error.contains("line 5"),
            "error should name the table and its line, got: {error}"
        );
    }

    /// With two mistakes in a file, the error names the one nearer the top,
    /// the way a compiler reads. toml 0.9 stopped visiting keys in document
    /// order unless the `preserve_order` feature is on, so without it this
    /// reported `colour` on line 4, alphabetically first, before `replcias`
    /// on line 3 (#1026).
    #[test]
    fn parse_config_reports_the_first_mistake_in_the_file() {
        let error = Config::parse("[app.web]\nimage = \"nginx\"\nreplcias = 3\ncolour = \"red\"\n")
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("replcias") && error.contains("line 3"),
            "error should name the first mistake, got: {error}"
        );
    }

    #[test]
    fn parse_config_only_apps() {
        let config = Config::parse(
            r#"
            [app.web]
            image = "myapp:v1"
            replicas = 3
            port = 8080

            [app.api]
            image = "api:v2"
        "#,
        )
        .unwrap();
        assert_eq!(config.app.len(), 2);
        assert!(config.app.contains_key("web"));
        assert!(config.app.contains_key("api"));
        assert!(config.job.is_empty());
    }

    #[test]
    fn parse_config_with_apps_and_jobs() {
        let config = Config::parse(
            r#"
            [app.web]
            image = "myapp:v1"

            [job.migrate]
            image = "myapp:v1"
            command = ["npm", "run", "migrate"]
            run_before = ["app.web"]
        "#,
        )
        .unwrap();
        assert_eq!(config.app.len(), 1);
        assert_eq!(config.job.len(), 1);
        assert_eq!(config.job["migrate"].run_before, vec!["app.web"]);
    }

    #[test]
    fn parse_config_with_all_resource_types() {
        let config = Config::parse(
            r#"
            [app.web]
            image = "myapp:v1"
            replicas = 3

            [job.cleanup]
            image = "cleanup:latest"
            schedule = "0 3 * * *"

            [namespace.backend]
            cpu = "8000m"
            memory = "16Gi"
            max_apps = 50

            [permission.deployer]
            actions = ["deploy", "scale"]
            apps = ["web"]
        "#,
        )
        .unwrap();
        assert_eq!(config.app.len(), 1);
        assert_eq!(config.job.len(), 1);
        assert_eq!(config.namespace.len(), 1);
        assert_eq!(config.permission.len(), 1);

        assert_eq!(config.namespace["backend"].max_apps, Some(50));
        assert_eq!(
            config.permission["deployer"].actions,
            vec!["deploy", "scale"]
        );
    }

    #[test]
    fn parse_config_from_whitepaper_example() {
        // The complete example from the whitepaper (updated for health object)
        let config = Config::parse(
            r#"
            [app.web]
            image = "myapp:v1.4.2"
            replicas = 3
            port = 8080
            memory = "128Mi-512Mi"
            cpu = "100m-500m"

            [app.web.health]
            path = "/healthz"

            [app.web.ingress]
            host = "myapp.com"

            [app.web.placement]
            required = ["region=us-east"]
            preferred = ["ssd=true"]

            [app.web.deploy]
            strategy = "rolling"
            max_unavailable = 1
            auto_rollback = true

            [app.web.env]
            DATABASE_URL = "ENC[AGE:YWdlLWVuY3J5cHRpb24...]"
            NODE_ENV = "production"

            [app.redis]
            image = "redis:7-alpine"
            port = 6379
            [[app.redis.volumes]]
            path = "/data"
            size = "10Gi"

            [job.db-migrate]
            image = "myapp:v1.4.2"
            command = ["npm", "run", "migrate"]
            run_before = ["app.api"]

            [job.cleanup]
            image = "cleanup:latest"
            schedule = "0 3 * * *"

            [namespace.team-backend]
            cpu = "8000m"
            memory = "16Gi"
            gpu = 2
            max_apps = 50
            max_replicas = 200

            [permission.deployer]
            actions = ["deploy", "scale", "logs", "metrics"]
            apps = ["web", "api"]
        "#,
        )
        .unwrap();

        assert_eq!(config.app.len(), 2);
        assert_eq!(config.job.len(), 2);
        assert_eq!(config.namespace.len(), 1);
        assert_eq!(config.permission.len(), 1);

        // Verify specific fields
        let web = &config.app["web"];
        assert_eq!(web.replicas, Replicas::Fixed(3));
        assert!(web.health.is_some());
        assert_eq!(
            web.health.as_ref().unwrap().path.as_deref(),
            Some("/healthz")
        );
        assert!(web.env.get("DATABASE_URL").unwrap().is_encrypted());
        assert!(!web.env.get("NODE_ENV").unwrap().is_encrypted());

        let redis = &config.app["redis"];
        assert_eq!(redis.volumes.len(), 1);
        assert_eq!(redis.volumes[0].size.as_deref(), Some("10Gi"));

        let ns = &config.namespace["team-backend"];
        assert_eq!(ns.gpu, Some(2));
        assert_eq!(ns.max_replicas, Some(200));
    }
}
