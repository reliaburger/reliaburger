//! Safe UI data types for the Brioche web dashboard.
//!
//! These types ensure sensitive data (encrypted env values) never
//! reaches the browser. They also carry chart configuration for
//! client-side uPlot initialisation.

use std::collections::BTreeMap;

use serde::Serialize;

use crate::bun::agent::InstanceStatus;
use crate::bun::cluster_view::NodeTagged;
use crate::config::EnvValue;
use crate::meat::deploy_types::DeployHistoryEntry;

use super::units::ChartUnit;

// ---------------------------------------------------------------------------
// SafeEnvValue
// ---------------------------------------------------------------------------

/// An environment variable value safe for UI display.
///
/// Encrypted values are replaced with `"[encrypted]"` so the raw
/// ciphertext never leaves the server, and plain values with
/// `"[redacted]"`: the dashboard is a read-only session, which may not read
/// what a read-only token can't read from the spec route (#2400).
#[derive(Debug, Clone, Serialize)]
pub struct SafeEnvValue {
    pub key: String,
    pub value: String,
    pub encrypted: bool,
}

/// Convert an app's env map into a safe representation.
pub fn safe_env(env: &BTreeMap<String, EnvValue>) -> Vec<SafeEnvValue> {
    env.iter()
        .map(|(k, v)| SafeEnvValue {
            key: k.clone(),
            value: match v {
                // A provider reference names where the secret lives, not
                // the secret, so it's safe to show.
                // No pattern tells a password from a feature flag, so
                // every plain value goes, as on the spec route (#1322).
                EnvValue::Plain(_) => crate::redact::REDACTED.to_string(),
                EnvValue::Provider(reference) => reference.as_str().to_string(),
                EnvValue::Encrypted(_) => "[encrypted]".to_string(),
            },
            encrypted: v.is_encrypted(),
        })
        .collect()
}

// ---------------------------------------------------------------------------
// ChartConfig
// ---------------------------------------------------------------------------

/// Configuration for a single uPlot time-series chart.
///
/// Serialised as JSON into an HTML `data-chart-config` attribute.
/// The client JS reads this to create uPlot instances and start
/// periodic data fetching.
#[derive(Debug, Clone, Serialize)]
pub struct ChartConfig {
    pub endpoint: String,
    pub title: String,
    /// How the axis and legend scale and label the values.
    pub unit: ChartUnit,
    pub refresh_secs: u32,
    pub range_secs: u64,
}

// ---------------------------------------------------------------------------
// Page data structs
// ---------------------------------------------------------------------------

/// Data backing the app detail page.
pub struct AppDetailData {
    /// Replica count from desired state, including instances not yet scheduled.
    pub desired_instances: usize,
    pub app_name: String,
    pub namespace: String,
    pub state: String,
    /// Why the scheduler won't place the app (its namespace quota has no
    /// room), when it won't.
    pub blocked: Option<String>,
    /// Replicas placed on a suspect or dead node, which may still run but
    /// nobody can see (#2835).
    pub unseen: Vec<crate::bun::summary::UnseenReplicas>,
    pub instances: Vec<InstanceStatus>,
    pub env: Vec<SafeEnvValue>,
    /// Every node's record of the app's deploys, oldest first.
    pub deploy_history: Vec<NodeTagged<DeployHistoryEntry>>,
    /// Members whose history is missing from `deploy_history`.
    pub history_warnings: Vec<String>,
    pub charts: Vec<ChartConfig>,
}

/// Data backing the node detail page.
pub struct NodeDetailData {
    pub name: String,
    pub state: String,
    pub app_count: usize,
    pub apps: Vec<InstanceStatus>,
    /// Why the node's workloads couldn't be listed, when it didn't answer.
    pub warning: Option<String>,
    pub charts: Vec<ChartConfig>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safe_env_masks_encrypted_values() {
        let mut env = BTreeMap::new();
        env.insert("PLAIN".to_string(), EnvValue::Plain("hello".to_string()));
        env.insert(
            "SECRET".to_string(),
            EnvValue::Encrypted("ENC[AGE:abc123]".to_string()),
        );

        let safe = safe_env(&env);
        assert_eq!(safe.len(), 2);

        let plain = safe.iter().find(|e| e.key == "PLAIN").unwrap();
        assert!(!plain.encrypted);

        let secret = safe.iter().find(|e| e.key == "SECRET").unwrap();
        assert_eq!(secret.value, "[encrypted]");
        assert!(secret.encrypted);
    }

    /// The dashboard is a read-only session, and a read-only token reading
    /// an app's spec gets no env value back (#1322), because no pattern can
    /// tell a password from a feature flag. The env page follows the same
    /// rule (#2400). A provider reference names where a secret lives, so it
    /// stays.
    #[test]
    fn safe_env_leaves_out_plain_values_and_keeps_provider_references() {
        let env: BTreeMap<String, EnvValue> =
            toml::from_str("DB_PASSWORD = 'hunter2'\nFROM_VAULT = 'PROVIDER[vault:kv/db]'\n")
                .unwrap();
        assert!(env["FROM_VAULT"].is_provider());

        let safe = safe_env(&env);
        let json = serde_json::to_string(&safe).unwrap();
        assert!(!json.contains("hunter2"), "{json}");
        let password = safe.iter().find(|e| e.key == "DB_PASSWORD").unwrap();
        assert_eq!(password.value, crate::redact::REDACTED);
        let from_vault = safe.iter().find(|e| e.key == "FROM_VAULT").unwrap();
        assert!(from_vault.value.contains("vault"), "{from_vault:?}");
    }

    #[test]
    fn safe_env_never_contains_enc_prefix() {
        let mut env = BTreeMap::new();
        env.insert(
            "DB_URL".to_string(),
            EnvValue::Encrypted("ENC[AGE:longciphertext==]".to_string()),
        );
        env.insert(
            "LOG_LEVEL".to_string(),
            EnvValue::Plain("debug".to_string()),
        );

        let safe = safe_env(&env);
        let json = serde_json::to_string(&safe).unwrap();
        assert!(!json.contains("ENC[AGE:"));
    }

    #[test]
    fn chart_config_serialises() {
        let cfg = ChartConfig {
            endpoint: "/v1/metrics?name=cpu".to_string(),
            title: "CPU Usage".to_string(),
            unit: ChartUnit::Percent,
            refresh_secs: 10,
            range_secs: 3600,
        };
        let json = serde_json::to_string(&cfg).unwrap();
        assert!(json.contains("\"endpoint\":\"/v1/metrics?name=cpu\""));
        assert!(json.contains("\"refresh_secs\":10"));
        assert!(json.contains(r#""unit":[{"factor":1.0,"suffix":"%"}]"#));
    }
}
