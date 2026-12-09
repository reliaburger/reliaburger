//! An app's spec, read back through the API (#1322).
//!
//! A controller that owns an app needs to see what the cluster holds for
//! it: its image, its resources, its replicas. The diagnostics read carries
//! counts and placements but none of that, so `GET
//! /v1/apps/{app}/{namespace}/spec` answers with the spec itself, the one
//! the cluster runs and, where it kept one, the one that was declared.
//!
//! The spec is where an app's secrets live, so the answer leaves them out,
//! in the app and in each init container and sidecar. An env value goes
//! when it's encrypted, when its name names a secret (`DB_PASSWORD`,
//! `API_TOKEN`, by the rule the log redactor uses) or when the redaction
//! rules recognise a credential in it (a token, a JWT, a URL's password,
//! `password=…`). Plain config such as `POOL_SIZE = "5"` stays, because
//! it's what you need to see to diagnose an app (#2857). `[security]
//! spec_redaction = "all"` hides every env value instead. A provider
//! reference always stays: it names where a secret lives, not the secret.
//! Every config file's inline content goes. The commands, arguments and
//! scripts keep their words, with anything the redaction rules recognise as
//! a secret taken out. The answer lists every field it redacted, and why.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

pub use crate::config::node::SpecRedaction;
use crate::config::{AppSpec, EnvValue};
use crate::council::types::DesiredState;
use crate::meat::types::AppId;
use crate::redact::{REDACTED, is_secret_key, redact_secrets};

/// What `GET /v1/apps/{app}/{namespace}/spec` answers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AppSpecView {
    /// The app's name.
    pub app: String,
    /// Its namespace.
    pub namespace: String,
    /// The controller token that owns it (#1125), if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    /// Whether GitOps owns it.
    #[serde(default)]
    pub gitops_owned: bool,
    /// The spec the cluster runs: the declared one with any policy
    /// defaults filled in (#1118) and each image tag bound to its digest.
    pub spec: AppSpec,
    /// The spec as it was declared, when the cluster kept one apart from
    /// the one it runs. Absent when the two are the same, or when a
    /// rollback wrote the spec.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub declared: Option<AppSpec>,
    /// Every field whose value this answer leaves out, as a dotted path
    /// such as `spec.env.DB_PASSWORD` or `declared.sidecar.proxy.env.TOKEN`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub redacted: Vec<String>,
    /// Why each path in `redacted` was left out, keyed by the same path.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub reasons: BTreeMap<String, RedactionReason>,
}

/// Why the spec read left a field out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RedactionReason {
    /// An encrypted value, `ENC[AGE:…]`.
    Encrypted,
    /// Its name, or the flag before it, names a secret: `DB_PASSWORD`,
    /// `API_TOKEN`, `--password`.
    SecretName,
    /// It holds something shaped like a credential: a token, a JWT, a
    /// private key, a URL's password or `password=…`.
    Credential,
    /// An inline config file's content, which can hold anything.
    ConfigFile,
    /// Plain config, hidden only because `[security] spec_redaction =
    /// "all"`.
    Strict,
}

/// The fields one redaction left out: each path in order, and why.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Redactions {
    /// Each redacted path, in the order the redaction found it.
    pub paths: Vec<String>,
    /// Why each path went.
    pub reasons: BTreeMap<String, RedactionReason>,
}

impl Redactions {
    fn hide(&mut self, path: String, reason: RedactionReason) {
        self.reasons.insert(path.clone(), reason);
        self.paths.push(path);
    }
}

/// The view of `id` in `desired`, with its secrets redacted as `mode`
/// says, or `None` when the cluster has no such app.
pub fn app_spec_view(
    desired: &DesiredState,
    id: &AppId,
    mode: SpecRedaction,
) -> Option<AppSpecView> {
    let stored = desired.apps.get(id)?;
    let mut redactions = Redactions::default();
    let spec = redact_spec(stored, "spec", mode, &mut redactions);
    let declared = desired
        .declared_apps
        .get(id)
        .filter(|declared| *declared != stored)
        .map(|declared| redact_spec(declared, "declared", mode, &mut redactions));
    Some(AppSpecView {
        app: id.name.clone(),
        namespace: id.namespace.clone(),
        owner: stored.owner.clone(),
        gitops_owned: desired.gitops_owned.apps.contains(id),
        spec,
        declared,
        redacted: redactions.paths,
        reasons: redactions.reasons,
    })
}

/// `spec` with its secrets left out as `mode` says, each redacted field's
/// path, under `prefix`, recorded in `redactions`. The deploy history route
/// (#2400) uses it too, so both reads of a spec leave out the same fields.
pub(crate) fn redact_spec(
    spec: &AppSpec,
    prefix: &str,
    mode: SpecRedaction,
    redactions: &mut Redactions,
) -> AppSpec {
    let mut spec = spec.clone();
    redact_env(&mut spec.env, &format!("{prefix}.env"), mode, redactions);
    redact_words(&mut spec.command, &format!("{prefix}.command"), redactions);
    redact_words(&mut spec.args, &format!("{prefix}.args"), redactions);
    redact_words(
        &mut spec.pre_stop,
        &format!("{prefix}.pre_stop"),
        redactions,
    );
    if let Some(script) = &mut spec.script {
        redact_text(script, &format!("{prefix}.script"), redactions);
    }
    // A probe or route path can carry a query string, `?token=…`.
    if let Some(health) = &mut spec.health {
        redact_text(
            &mut health.path,
            &format!("{prefix}.health.path"),
            redactions,
        );
    }
    if let Some(path) = spec
        .ingress
        .as_mut()
        .and_then(|ingress| ingress.path.as_mut())
    {
        redact_text(path, &format!("{prefix}.ingress.path"), redactions);
    }
    for file in &mut spec.config_file {
        if file.content.is_some() {
            file.content = Some(REDACTED.to_string());
            redactions.hide(
                format!("{prefix}.config_file.{}.content", file.path.display()),
                RedactionReason::ConfigFile,
            );
        }
    }
    for (index, init) in spec.init.iter_mut().enumerate() {
        let path = format!("{prefix}.init.{index}");
        redact_env(&mut init.env, &format!("{path}.env"), mode, redactions);
        redact_words(&mut init.command, &format!("{path}.command"), redactions);
    }
    for sidecar in &mut spec.sidecar {
        let path = format!("{prefix}.sidecar.{}", sidecar.name);
        redact_env(&mut sidecar.env, &format!("{path}.env"), mode, redactions);
        redact_words(&mut sidecar.command, &format!("{path}.command"), redactions);
        redact_words(&mut sidecar.args, &format!("{path}.args"), redactions);
    }
    spec
}

/// Replace each secret value in `env` with [`REDACTED`], keeping provider
/// references and, unless `mode` is [`SpecRedaction::All`], plain config.
fn redact_env(
    env: &mut BTreeMap<String, EnvValue>,
    prefix: &str,
    mode: SpecRedaction,
    redactions: &mut Redactions,
) {
    for (key, value) in env.iter_mut() {
        if let Some(reason) = why_secret(key, value, mode) {
            *value = EnvValue::Plain(REDACTED.to_string());
            redactions.hide(format!("{prefix}.{key}"), reason);
        }
    }
}

/// Why the env value `key = value` must be hidden, or `None` to show it.
/// The most telling reason wins: `strict` is only for a value nothing but
/// the setting would hide.
fn why_secret(key: &str, value: &EnvValue, mode: SpecRedaction) -> Option<RedactionReason> {
    let text = match value {
        EnvValue::Provider(_) => return None,
        EnvValue::Encrypted(_) => return Some(RedactionReason::Encrypted),
        EnvValue::Plain(text) => text,
    };
    if is_secret_key(key) {
        Some(RedactionReason::SecretName)
    } else if redact_secrets(text) != *text {
        // The whole value goes, not just the part the rules recognise: an
        // env value is a single setting, and its remainder (a username, a
        // JVM flag's neighbour) is rarely worth the risk.
        Some(RedactionReason::Credential)
    } else if mode == SpecRedaction::All {
        Some(RedactionReason::Strict)
    } else {
        None
    }
}

/// Take any secret the redaction rules recognise out of each word, and
/// redact a whole word when the word before it names a secret: the value
/// of `--password hunter2`, `--db-token abc` or `DB_PASSWORD hunter2`.
///
/// A short flag with its value joined on, such as MySQL's `-phunter2`,
/// isn't caught: `p` names a password only to MySQL, and redacting every
/// word that starts with `-p` would take out `-port` too.
fn redact_words(words: &mut [String], prefix: &str, redactions: &mut Redactions) {
    let mut after_secret_flag = false;
    for (index, word) in words.iter_mut().enumerate() {
        let path = format!("{prefix}.{index}");
        let names_secret = names_a_secret(word);
        if after_secret_flag {
            *word = REDACTED.to_string();
            redactions.hide(path, RedactionReason::SecretName);
        } else {
            redact_text(word, &path, redactions);
        }
        after_secret_flag = names_secret;
    }
}

/// Whether `word` is a flag or key naming a secret whose value is the next
/// word: `--password`, `-token` or `DB_PASSWORD`, with no `=` (a word with
/// one carries its own value, which [`redact_text`] takes out).
fn names_a_secret(word: &str) -> bool {
    !word.contains('=') && is_secret_key(word.trim_start_matches('-'))
}

/// Take any secret the redaction rules recognise out of `text`, naming
/// `path` in `redactions` when one was there.
fn redact_text(text: &mut String, path: &str, redactions: &mut Redactions) {
    let clean = redact_secrets(text);
    if clean != *text {
        *text = clean;
        redactions.hide(path.to_string(), RedactionReason::Credential);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn desired_with(manifest: &str) -> (DesiredState, AppId) {
        let config = crate::config::Config::parse(manifest).unwrap();
        let (name, spec) = config.app.into_iter().next().unwrap();
        let id = AppId::new(&name, spec.namespace.as_deref().unwrap_or("default"));
        let mut desired = DesiredState::default();
        desired.apps.insert(id.clone(), spec);
        (desired, id)
    }

    fn reason(view: &AppSpecView, path: &str) -> Option<RedactionReason> {
        view.reasons.get(path).copied()
    }

    #[test]
    fn plain_config_is_shown_and_secrets_are_redacted_with_their_reasons() {
        let (desired, id) = desired_with(
            "[app.web]\nimage = 'web:v1'\n\
             [app.web.env]\nPOOL_SIZE = '5'\nLOG_LEVEL = 'debug'\n\
             DB_PASSWORD = 'hunter2'\nAPI_TOKEN = 'y0ken'\n\
             SEALED = 'ENC[AGE:abc123]'\nVAULT = 'PROVIDER[vault:kv/web]'\n",
        );
        let view = app_spec_view(&desired, &id, SpecRedaction::Secrets).unwrap();
        let env = &view.spec.env;
        assert_eq!(env["POOL_SIZE"], EnvValue::Plain("5".into()));
        assert_eq!(env["LOG_LEVEL"], EnvValue::Plain("debug".into()));
        assert_eq!(env["DB_PASSWORD"], EnvValue::Plain(REDACTED.into()));
        assert_eq!(env["API_TOKEN"], EnvValue::Plain(REDACTED.into()));
        assert_eq!(env["SEALED"], EnvValue::Plain(REDACTED.into()));
        assert!(matches!(env["VAULT"], EnvValue::Provider(_)));
        assert_eq!(
            view.redacted,
            [
                "spec.env.API_TOKEN",
                "spec.env.DB_PASSWORD",
                "spec.env.SEALED"
            ]
        );
        assert_eq!(
            reason(&view, "spec.env.API_TOKEN"),
            Some(RedactionReason::SecretName)
        );
        assert_eq!(
            reason(&view, "spec.env.DB_PASSWORD"),
            Some(RedactionReason::SecretName)
        );
        assert_eq!(
            reason(&view, "spec.env.SEALED"),
            Some(RedactionReason::Encrypted)
        );
        assert_eq!(view.reasons.len(), view.redacted.len());
        let json = serde_json::to_string(&view).unwrap();
        for secret in ["hunter2", "y0ken", "abc123"] {
            assert!(!json.contains(secret), "{secret} leaked: {json}");
        }
        assert!(
            json.contains(r#""spec.env.API_TOKEN":"secret_name""#),
            "{json}"
        );
    }

    #[test]
    fn a_credential_under_a_bland_name_is_redacted() {
        let jwt = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJ3ZWIifQ.c2lnbmF0dXJl";
        let token = format!("rbrg_{}", "c".repeat(40));
        let (desired, id) = desired_with(&format!(
            "[app.web]\nimage = 'web:v1'\n\
             [app.web.env]\nDATABASE_URL = 'postgres://app:hunter2@db/app'\n\
             AUTH = 'Bearer {jwt}'\nJOIN = '{token}'\n\
             JAVA_OPTS = '-Xmx512m -Ddb.password=hunter3'\nDB_HOST = 'db.internal'\n"
        ));
        let view = app_spec_view(&desired, &id, SpecRedaction::Secrets).unwrap();
        let json = serde_json::to_string(&view).unwrap();
        for secret in ["hunter2", "hunter3", jwt, token.as_str()] {
            assert!(!json.contains(secret), "{secret} leaked: {json}");
        }
        for key in ["DATABASE_URL", "AUTH", "JOIN", "JAVA_OPTS"] {
            let path = format!("spec.env.{key}");
            assert_eq!(
                view.spec.env[key],
                EnvValue::Plain(REDACTED.into()),
                "{key}"
            );
            assert_eq!(
                reason(&view, &path),
                Some(RedactionReason::Credential),
                "{key}"
            );
        }
        assert_eq!(
            view.spec.env["DB_HOST"],
            EnvValue::Plain("db.internal".into())
        );
    }

    #[test]
    fn strict_mode_hides_every_env_value_but_a_provider_reference() {
        let (desired, id) = desired_with(
            "[app.web]\nimage = 'web:v1'\n\
             [app.web.env]\nPOOL_SIZE = '5'\nDB_PASSWORD = 'hunter2'\n\
             SEALED = 'ENC[AGE:abc123]'\nVAULT = 'PROVIDER[vault:kv/web]'\n\
             [[app.web.sidecar]]\nname = 'proxy'\nimage = 'proxy:v1'\nenv = { WORKERS = '4' }\n",
        );
        let view = app_spec_view(&desired, &id, SpecRedaction::All).unwrap();
        let env = &view.spec.env;
        assert_eq!(env["POOL_SIZE"], EnvValue::Plain(REDACTED.into()));
        assert_eq!(env["DB_PASSWORD"], EnvValue::Plain(REDACTED.into()));
        assert!(matches!(env["VAULT"], EnvValue::Provider(_)));
        assert_eq!(
            view.spec.sidecar[0].env["WORKERS"],
            EnvValue::Plain(REDACTED.into())
        );
        assert_eq!(
            view.redacted,
            [
                "spec.env.DB_PASSWORD",
                "spec.env.POOL_SIZE",
                "spec.env.SEALED",
                "spec.sidecar.proxy.env.WORKERS",
            ]
        );
        // The most telling reason wins; `strict` is for what only the
        // setting hid.
        assert_eq!(
            reason(&view, "spec.env.DB_PASSWORD"),
            Some(RedactionReason::SecretName)
        );
        assert_eq!(
            reason(&view, "spec.env.SEALED"),
            Some(RedactionReason::Encrypted)
        );
        assert_eq!(
            reason(&view, "spec.env.POOL_SIZE"),
            Some(RedactionReason::Strict)
        );
        let json = serde_json::to_string(&view).unwrap();
        assert!(
            !json.contains("hunter2") && !json.contains("abc123"),
            "{json}"
        );
    }

    #[test]
    fn the_setting_reads_secrets_by_default_and_all_when_asked() {
        let config = crate::config::NodeConfig::parse("").unwrap();
        assert_eq!(config.security.spec_redaction, SpecRedaction::Secrets);
        let config =
            crate::config::NodeConfig::parse("[security]\nspec_redaction = 'all'\n").unwrap();
        assert_eq!(config.security.spec_redaction, SpecRedaction::All);
        assert!(crate::config::NodeConfig::parse("[security]\nspec_redaction = 'none'\n").is_err());
    }

    #[test]
    fn sidecar_and_init_env_and_config_file_content_are_redacted() {
        let (desired, id) = desired_with(
            "[app.web]\nimage = 'web:v1'\n\
             [[app.web.config_file]]\npath = '/etc/web.conf'\ncontent = 'password=hunter2'\n\
             [[app.web.init]]\nimage = 'migrate:v1'\ncommand = ['migrate']\nenv = { DB_URL = 'postgres://u:hunter2@db/x' }\n\
             [[app.web.sidecar]]\nname = 'proxy'\nimage = 'proxy:v1'\nenv = { TOKEN = 'hunter2' }\n",
        );
        let view = app_spec_view(&desired, &id, SpecRedaction::Secrets).unwrap();
        let json = serde_json::to_string(&view).unwrap();
        assert!(!json.contains("hunter2"), "{json}");
        assert_eq!(
            view.redacted,
            [
                "spec.config_file./etc/web.conf.content",
                "spec.init.0.env.DB_URL",
                "spec.sidecar.proxy.env.TOKEN",
            ]
        );
        assert_eq!(view.spec.image.as_deref(), Some("web:v1"));
        assert_eq!(view.spec.init[0].command, ["migrate"]);
    }

    #[test]
    fn a_secret_in_a_command_is_taken_out_and_the_rest_kept() {
        let token = format!("rbrg_{}", "a".repeat(40));
        let (desired, id) = desired_with(&format!(
            "[app.web]\nimage = 'web:v1'\ncommand = ['serve', '--token', '{token}']\n"
        ));
        let view = app_spec_view(&desired, &id, SpecRedaction::Secrets).unwrap();
        assert_eq!(view.spec.command[0], "serve");
        assert_eq!(view.spec.command[1], "--token");
        assert!(
            !view.spec.command[2].contains(&token),
            "{:?}",
            view.spec.command
        );
        assert_eq!(view.redacted, ["spec.command.2"]);
    }

    #[test]
    fn the_declared_spec_is_shown_only_when_it_differs() {
        let (mut desired, id) = desired_with("[app.web]\nimage = 'web:v1'\n");
        assert!(
            app_spec_view(&desired, &id, SpecRedaction::Secrets)
                .unwrap()
                .declared
                .is_none()
        );
        let declared = desired.apps[&id].clone();
        desired.declared_apps.insert(id.clone(), declared.clone());
        assert!(
            app_spec_view(&desired, &id, SpecRedaction::Secrets)
                .unwrap()
                .declared
                .is_none()
        );
        // A policy default filled in the memory the app left out.
        let (filled, _) = desired_with("[app.web]\nimage = 'web:v1'\nmemory = '256Mi'\n");
        desired.apps = filled.apps;
        let view = app_spec_view(&desired, &id, SpecRedaction::Secrets).unwrap();
        assert!(view.spec.memory.is_some());
        assert_eq!(view.declared, Some(declared));
    }

    #[test]
    fn a_secret_passed_as_the_next_argument_is_redacted() {
        let (desired, id) = desired_with(
            "[app.web]\nimage = 'web:v1'\n\
             command = ['serve', '--password', 'hunter2', '--port', '8080']\n\
             args = ['--db-token', 'abc123', 'DB_PASSWORD', 'hunter3']\n\
             pre_stop = ['drain', '--api-key', 'k3y']\n\
             [[app.web.init]]\nimage = 'migrate:v1'\ncommand = ['migrate', '--secret', 's3cret']\n\
             [[app.web.sidecar]]\nname = 'proxy'\nimage = 'proxy:v1'\n\
             command = ['proxy', '-token', 't0ken']\nargs = ['--access-key', 'AKIA']\n",
        );
        let view = app_spec_view(&desired, &id, SpecRedaction::Secrets).unwrap();
        assert_eq!(
            view.spec.command,
            ["serve", "--password", REDACTED, "--port", "8080"]
        );
        assert_eq!(
            view.spec.args,
            ["--db-token", REDACTED, "DB_PASSWORD", REDACTED]
        );
        assert_eq!(view.spec.pre_stop, ["drain", "--api-key", REDACTED]);
        assert_eq!(view.spec.init[0].command, ["migrate", "--secret", REDACTED]);
        assert_eq!(view.spec.sidecar[0].command, ["proxy", "-token", REDACTED]);
        assert_eq!(view.spec.sidecar[0].args, ["--access-key", REDACTED]);
        let json = serde_json::to_string(&view).unwrap();
        for secret in [
            "hunter2", "hunter3", "abc123", "k3y", "s3cret", "t0ken", "AKIA",
        ] {
            assert!(!json.contains(secret), "{secret} leaked: {json}");
        }
        assert!(view.redacted.contains(&"spec.command.2".to_string()));
        assert!(view.redacted.contains(&"spec.args.1".to_string()));
        assert!(
            view.redacted
                .contains(&"spec.sidecar.proxy.command.2".to_string())
        );
    }

    #[test]
    fn a_secret_joined_to_its_flag_is_redacted_and_the_next_word_kept() {
        let (desired, id) = desired_with(
            "[app.web]\nimage = 'web:v1'\n\
             command = ['serve', '--password=hunter2', '--db-token=abc123', '--port', '8080']\n",
        );
        let view = app_spec_view(&desired, &id, SpecRedaction::Secrets).unwrap();
        let json = serde_json::to_string(&view).unwrap();
        assert!(
            !json.contains("hunter2") && !json.contains("abc123"),
            "{json}"
        );
        assert_eq!(view.spec.command[3..], ["--port", "8080"]);
    }

    #[test]
    fn a_token_in_a_health_or_ingress_path_is_redacted() {
        let token = format!("rbrg_{}", "b".repeat(40));
        let (desired, id) = desired_with(&format!(
            "[app.web]\nimage = 'web:v1'\nport = 8080\n\
             [app.web.health]\npath = '/healthz?token={token}'\n\
             [app.web.ingress]\nhost = 'web.example.com'\npath = '/hook?api_key=hunter2'\n"
        ));
        let view = app_spec_view(&desired, &id, SpecRedaction::Secrets).unwrap();
        let json = serde_json::to_string(&view).unwrap();
        assert!(
            !json.contains(&token) && !json.contains("hunter2"),
            "{json}"
        );
        assert!(
            view.spec
                .health
                .unwrap()
                .path
                .starts_with("/healthz?token=")
        );
        assert!(view.redacted.contains(&"spec.health.path".to_string()));
        assert!(view.redacted.contains(&"spec.ingress.path".to_string()));
    }

    #[test]
    fn an_unknown_app_has_no_view() {
        let (desired, _) = desired_with("[app.web]\nimage = 'web:v1'\n");
        assert!(
            app_spec_view(
                &desired,
                &AppId::new("db", "default"),
                SpecRedaction::Secrets
            )
            .is_none()
        );
    }
}
