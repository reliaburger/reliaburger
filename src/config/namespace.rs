/// Namespace resource quota specification.
///
/// Namespaces provide optional workload isolation with resource budgets.
/// The cluster uses a single default namespace unless others are created.
use serde::{Deserialize, Serialize};

/// Resource quotas for a namespace.
///
/// All quota fields are optional — omitted fields mean no quota for that
/// resource. Every namespace has its own secret encryption key, declared
/// or not, so there's no setting for it (#3409).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NamespaceSpec {
    /// Total CPU budget, e.g. "8000m".
    pub cpu: Option<String>,
    /// Total memory budget, e.g. "16Gi".
    pub memory: Option<String>,
    /// Total GPU count available to this namespace.
    pub gpu: Option<u32>,
    /// Maximum number of distinct apps allowed.
    pub max_apps: Option<u32>,
    /// Maximum total replica count across all apps.
    pub max_replicas: Option<u32>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_namespace_with_all_fields() {
        let toml_str = r#"
            cpu = "8000m"
            memory = "16Gi"
            gpu = 2
            max_apps = 50
            max_replicas = 200
        "#;
        let ns: NamespaceSpec = toml::from_str(toml_str).unwrap();
        assert_eq!(ns.cpu.as_deref(), Some("8000m"));
        assert_eq!(ns.memory.as_deref(), Some("16Gi"));
        assert_eq!(ns.gpu, Some(2));
        assert_eq!(ns.max_apps, Some(50));
        assert_eq!(ns.max_replicas, Some(200));
    }

    #[test]
    fn parse_namespace_with_partial_fields() {
        let toml_str = r#"cpu = "4000m""#;
        let ns: NamespaceSpec = toml::from_str(toml_str).unwrap();
        assert_eq!(ns.cpu.as_deref(), Some("4000m"));
        assert_eq!(ns.memory, None);
        assert_eq!(ns.gpu, None);
        assert_eq!(ns.max_apps, None);
        assert_eq!(ns.max_replicas, None);
    }

    #[test]
    fn a_namespace_that_sets_nothing_is_still_a_namespace() {
        let ns: NamespaceSpec = toml::from_str("").unwrap();
        assert_eq!(ns.cpu, None);
    }

    /// #3409: every namespace has its own key, so the old opt-in is gone
    /// and a config that still sets it is told so by the parser.
    #[test]
    fn the_secret_key_setting_is_gone() {
        let error = toml::from_str::<NamespaceSpec>("secret_key = true").unwrap_err();
        assert!(error.to_string().contains("secret_key"), "{error}");
    }
}
