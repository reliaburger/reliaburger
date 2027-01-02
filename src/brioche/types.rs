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
/// ciphertext never leaves the server. A plain value is shown or replaced
/// with `"[redacted]"` by the spec route's rule,
/// [`crate::bun::spec_read::why_secret`] (#2400, #2857), so the dashboard,
/// a read-only session, shows what a read-only token reads there and no more.
#[derive(Debug, Clone, Serialize)]
pub struct SafeEnvValue {
    pub key: String,
    pub value: String,
    pub encrypted: bool,
}

/// Convert an app's env map into a safe representation, hiding what
/// `mode` (`[security] spec_redaction`) says to hide.
pub fn safe_env(
    env: &BTreeMap<String, EnvValue>,
    mode: crate::bun::spec_read::SpecRedaction,
) -> Vec<SafeEnvValue> {
    env.iter()
        .map(|(k, v)| SafeEnvValue {
            key: k.clone(),
            value: match v {
                EnvValue::Encrypted(_) => "[encrypted]".to_string(),
                _ if crate::bun::spec_read::why_secret(k, v, mode).is_some() => {
                    crate::redact::REDACTED.to_string()
                }
                // A provider reference names where the secret lives, not
                // the secret, so it's safe to show, like plain config.
                EnvValue::Provider(reference) => reference.as_str().to_string(),
                EnvValue::Plain(value) => value.clone(),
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
    /// A sentence for why the scheduler won't place all of the app, when it
    /// won't: its namespace quota has no room, or it waits for the node that
    /// holds its volume.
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

        let safe = safe_env(&env, crate::bun::spec_read::SpecRedaction::Secrets);
        assert_eq!(safe.len(), 2);

        let plain = safe.iter().find(|e| e.key == "PLAIN").unwrap();
        assert!(!plain.encrypted);

        let secret = safe.iter().find(|e| e.key == "SECRET").unwrap();
        assert_eq!(secret.value, "[encrypted]");
        assert!(secret.encrypted);
    }

    /// The dashboard is a read-only session, so its env page hides what
    /// the spec route hides, by the same rule (#2400, #2857): secrets go,
    /// plain config stays, and strict mode hides every plain value. A
    /// provider reference names where a secret lives, so it stays.
    #[test]
    fn safe_env_hides_secrets_shows_plain_config_and_keeps_provider_references() {
        let env: BTreeMap<String, EnvValue> = toml::from_str(
            "DB_PASSWORD = 'hunter2'\nPOOL_SIZE = '5'\nFROM_VAULT = 'PROVIDER[vault:kv/db]'\n",
        )
        .unwrap();
        let strict = safe_env(&env, crate::bun::spec_read::SpecRedaction::All);
        let pool = strict.iter().find(|e| e.key == "POOL_SIZE").unwrap();
        assert_eq!(pool.value, crate::redact::REDACTED);
        let pool = safe_env(&env, crate::bun::spec_read::SpecRedaction::Secrets);
        let pool = pool.iter().find(|e| e.key == "POOL_SIZE").unwrap();
        assert_eq!(pool.value, "5");
        assert!(env["FROM_VAULT"].is_provider());

        let safe = safe_env(&env, crate::bun::spec_read::SpecRedaction::Secrets);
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

        let safe = safe_env(&env, crate::bun::spec_read::SpecRedaction::Secrets);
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
