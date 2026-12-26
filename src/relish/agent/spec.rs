//! `relish agent spec`: an app's spec, read-only, with its secrets left out
//! (#2792).
//!
//! A read-only token had no command that showed how an app is configured.
//! Agents asked about one tried `relish exec APP -- env`, which a read-only
//! token can't run, or `curl` against the API. The API already answers the
//! question: `GET /v1/apps/{app}/{namespace}/spec` (#1322) returns the spec
//! the cluster runs and, where it kept one apart, the one that was
//! declared. Plain configuration values are shown; secret values (by name
//! or shape), inline config files and secrets in a command line read
//! `[redacted]` before the answer leaves the leader (#2860). This command puts that answer in the envelope; it redacts
//! nothing itself, so the two can't disagree about what's a secret.

use schemars::JsonSchema;
use serde::Serialize;
use serde_json::Value;

use super::budget::{self, Rendered};
use super::envelope::{AgentError, BuildInfo, CommandName, Envelope, ErrorCode, NextStep};
use crate::bun::spec_read::AppSpecView;
use crate::relish::client::BunClient;

/// `relish agent spec`'s arguments.
#[derive(Debug, Clone, clap::Args)]
pub struct SpecArgs {
    /// The app whose spec to read.
    pub app: String,
    /// The namespace it lives in.
    #[arg(long, default_value = "default")]
    pub namespace: String,
}

/// `data` for `relish agent spec`.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct SpecData {
    /// The app.
    pub app: String,
    /// Its namespace.
    pub namespace: String,
    /// The controller token that owns it, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    /// Whether GitOps owns it.
    pub gitops_owned: bool,
    /// The spec the cluster runs, as `relish apply` reads it: the declared
    /// one with policy defaults filled in and each image tag bound to its
    /// digest. Plain configuration values are shown; secret values (by
    /// name or shape) read `[redacted]`. A provider reference stays.
    pub spec: Value,
    /// The spec as declared, when it differs from the one the cluster
    /// runs; absent when they're the same.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub declared: Option<Value>,
    /// Every field whose value was left out, as a dotted path such as
    /// `spec.env.DB_PASSWORD`.
    pub redacted: Vec<String>,
}

impl SpecData {
    /// The envelope's `data` for what the API answered.
    fn from_view(view: AppSpecView) -> Result<Self, serde_json::Error> {
        Ok(SpecData {
            spec: serde_json::to_value(&view.spec)?,
            declared: view
                .declared
                .as_ref()
                .map(serde_json::to_value)
                .transpose()?,
            app: view.app,
            namespace: view.namespace,
            owner: view.owner,
            gitops_owned: view.gitops_owned,
            redacted: view.redacted,
        })
    }
}

/// The envelope for `view`, the API's answer.
pub fn answer(view: AppSpecView, build: BuildInfo, max_bytes: usize, rerun: &str) -> Rendered {
    let data = match SpecData::from_view(view) {
        Ok(data) => data,
        Err(error) => {
            return failure(
                build,
                AgentError::new(
                    ErrorCode::Internal,
                    format!("the spec didn't serialise: {error}"),
                ),
                max_bytes,
                rerun,
            );
        }
    };
    let app = super::shell_quote(&data.app);
    let namespace = super::shell_quote(&data.namespace);
    let envelope = Envelope::answered(CommandName::Spec, build, data)
        .with_next(NextStep {
            run: format!("relish agent explain --placement {app} --namespace {namespace}"),
            why: "where each replica runs, or why it has no node".to_string(),
            read_only: true,
        })
        .with_next(NextStep {
            run: format!("relish agent timeline --app {app} --namespace {namespace}"),
            why: "the deploys and events that changed it".to_string(),
            read_only: true,
        });
    budget::render(&envelope, max_bytes, rerun)
}

/// Run `relish agent spec` against the configured cluster.
pub async fn run(args: &SpecArgs, max_bytes: usize, rerun: &str) -> Rendered {
    run_with(
        args,
        &BunClient::local().await,
        BuildInfo::current(),
        max_bytes,
        rerun,
    )
    .await
}

/// [`run`] against `client`, for the tests.
pub async fn run_with(
    args: &SpecArgs,
    client: &BunClient,
    build: BuildInfo,
    max_bytes: usize,
    rerun: &str,
) -> Rendered {
    match client.app_spec(&args.app, &args.namespace).await {
        Ok(view) => answer(view, build, max_bytes, rerun),
        Err(error) => {
            let mut error = AgentError::from(&error);
            if error.code == ErrorCode::NotFound {
                error = error.with_hint(format!(
                    "relish agent context lists the apps; is {:?} in namespace {:?}?",
                    args.app, args.namespace
                ));
            }
            failure(build, error, max_bytes, rerun)
        }
    }
}

fn failure(build: BuildInfo, error: AgentError, max_bytes: usize, rerun: &str) -> Rendered {
    let envelope: Envelope<()> = Envelope::failed(CommandName::Spec, build, error);
    budget::render(&envelope, max_bytes, rerun)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bun::spec_read::app_spec_view;
    use crate::council::types::DesiredState;
    use crate::meat::types::AppId;
    use crate::relish::agent::{DEFAULT_MAX_BYTES, ExitStatus};
    use axum::response::IntoResponse;
    use axum::routing::get;
    use clap::Parser;

    /// The planted secrets of #1679's `payments-leaky` scenario.
    const LEAKY: &str = "[app.payments]\nimage = 'payments:v3'\nreplicas = 2\nport = 8080\n\
         command = ['serve', '--api-key', 'sk_live_planted']\n\
         [app.payments.env]\nLOG_LEVEL = 'info'\nSTRIPE_SECRET = 'sk_live_planted'\n\
         DB_URL = 'postgres://payments:hunter2@db/payments'\n\
         VAULTED = 'PROVIDER[vault:kv/payments]'\n";

    #[derive(Debug, Parser)]
    struct TestCli {
        #[command(flatten)]
        args: SpecArgs,
    }

    fn args(line: &str) -> SpecArgs {
        let mut argv = vec!["spec"];
        argv.extend(line.split_whitespace());
        TestCli::try_parse_from(argv).unwrap().args
    }

    fn build() -> BuildInfo {
        BuildInfo {
            version: "0.3.6".to_string(),
            commit: Some("a1b2c3d4e5f60718293a4b5c6d7e8f9012345678".to_string()),
            dirty: Some(false),
            source_digest: None,
        }
    }

    /// The leader's own view of `manifest`'s only app, redacted the way the
    /// API redacts it.
    fn view_of(manifest: &str) -> AppSpecView {
        let config = crate::config::Config::parse(manifest).unwrap();
        let (name, spec) = config.app.into_iter().next().unwrap();
        let id = AppId::new(&name, spec.namespace.as_deref().unwrap_or("default"));
        let mut desired = DesiredState::default();
        desired.apps.insert(id.clone(), spec);
        app_spec_view(&desired, &id, crate::config::node::SpecRedaction::Secrets).unwrap()
    }

    /// A node that answers the spec route for `payments` in `default` and
    /// 404s for anything else, as the real handler does.
    async fn fake_node(view: AppSpecView) -> String {
        let app = axum::Router::new().route(
            "/v1/apps/{app}/{namespace}/spec",
            get(
                move |axum::extract::Path((app, namespace)): axum::extract::Path<(
                    String,
                    String,
                )>| {
                    let view = view.clone();
                    async move {
                        if app == view.app && namespace == view.namespace {
                            axum::Json(view).into_response()
                        } else {
                            (
                                axum::http::StatusCode::NOT_FOUND,
                                axum::Json(serde_json::json!({
                                    "error": format!("no app {app:?} in namespace {namespace:?}")
                                })),
                            )
                                .into_response()
                        }
                    }
                },
            ),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{address}")
    }

    #[test]
    fn snapshot_of_a_spec() {
        let rendered = answer(
            view_of(LEAKY),
            build(),
            DEFAULT_MAX_BYTES,
            "relish agent spec payments",
        );
        let value: Value = serde_json::from_str(&rendered.json).unwrap();
        insta::assert_json_snapshot!(value);
    }

    #[tokio::test]
    async fn a_spec_shows_plain_values_and_redacts_secret_ones() {
        let url = fake_node(view_of(LEAKY)).await;
        let rendered = run_with(
            &args("payments"),
            &crate::relish::client::BunClient::new(&url),
            build(),
            DEFAULT_MAX_BYTES,
            "relish agent spec payments",
        )
        .await;
        assert_eq!(rendered.exit, ExitStatus::Answered);
        for secret in ["sk_live_planted", "hunter2"] {
            assert!(!rendered.json.contains(secret), "{}", rendered.json);
        }
        let value: Value = serde_json::from_str(&rendered.json).unwrap();
        assert_eq!(value["command"], "spec");
        let env = &value["data"]["spec"]["env"];
        // #2860: plain config is shown; a secret by name or shape isn't.
        assert_eq!(env["LOG_LEVEL"], "info", "{env}");
        for key in ["STRIPE_SECRET", "DB_URL"] {
            assert_eq!(env[key], crate::redact::REDACTED, "{env}");
        }
        // A provider reference names where the secret lives, not the secret.
        assert_ne!(env["VAULTED"], crate::redact::REDACTED, "{env}");
        assert_eq!(value["data"]["spec"]["image"], "payments:v3");
        assert_eq!(value["data"]["spec"]["replicas"], 2);
        let redacted = value["data"]["redacted"].to_string();
        assert!(redacted.contains("spec.env.STRIPE_SECRET"), "{redacted}");
        assert!(redacted.contains("spec.command.2"), "{redacted}");
        assert!(
            value["next"]
                .as_array()
                .unwrap()
                .iter()
                .all(|step| step["read_only"] == true)
        );
    }

    #[tokio::test]
    async fn an_unknown_app_is_not_found_with_a_hint() {
        let url = fake_node(view_of(LEAKY)).await;
        let rendered = run_with(
            &args("billing --namespace shop"),
            &crate::relish::client::BunClient::new(&url),
            build(),
            DEFAULT_MAX_BYTES,
            "relish agent spec billing --namespace shop",
        )
        .await;
        let value: Value = serde_json::from_str(&rendered.json).unwrap();
        assert_eq!(value["ok"], false);
        assert_eq!(value["error"]["code"], "not_found");
        let hint = value["error"]["hint"].as_str().unwrap();
        assert!(hint.contains("relish agent context"), "{hint}");
    }

    #[tokio::test]
    async fn an_unreachable_cluster_is_an_unreachable_failure() {
        let url = crate::refused_address::refused_url();
        let rendered = run_with(
            &args("payments"),
            &crate::relish::client::BunClient::new(&url),
            build(),
            DEFAULT_MAX_BYTES,
            "relish agent spec payments",
        )
        .await;
        assert_eq!(rendered.exit, ExitStatus::Unreachable);
        let value: Value = serde_json::from_str(&rendered.json).unwrap();
        assert_eq!(value["command"], "spec");
        assert_eq!(value["error"]["code"], "unreachable");
    }
}
