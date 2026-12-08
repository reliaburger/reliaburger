//! `--collect`: evidence the report reads from the cluster itself (#2793).
//!
//! In the agent benchmark (#1679) no draft passed `--evidence`: agents
//! copied log lines into `--what-happened` by hand, so the redaction never
//! saw them, and agents in a sandbox couldn't write an evidence file at all.
//! `--collect logs=payments` runs `relish agent logs payments` in this
//! process instead, and its envelope goes through the same scrubber as a
//! file would. Only read-only commands can be collected, and each one is
//! the command an agent could have typed, so the manifest names it.

use serde_json::Value;

use super::super::envelope::{AgentError, BuildInfo, ErrorCode};
use super::super::{AgentCommand, AgentOptions, diagnose, logs, shell_quote, timeline};
use crate::relish::client::BunClient;
use crate::relish::commands::unix_now;

/// The budget each collected answer gets: 8 KiB, so four of them still fit
/// the 32 KiB `issue.md` quotes inline. A bigger answer is trimmed and
/// says so, as it would be for an agent.
pub const COLLECT_MAX_BYTES: usize = 8 * 1024;

/// One `--collect` value: which read-only command to run, on which app.
// TODO(#2792): `spec=APP`, once `relish agent spec` lands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Collect {
    /// `logs=APP`: `relish agent logs APP`, whose lines stay in the report.
    Logs(String),
    /// `diagnose` or `diagnose=APP`: `relish agent diagnose [--app APP]`.
    Diagnose(Option<String>),
    /// `timeline=APP`: `relish agent timeline --app APP`.
    Timeline(String),
}

/// What `--collect` accepts, for its error messages.
const KINDS: &str = "logs=APP, diagnose, diagnose=APP or timeline=APP";

/// Parse one `--collect` value, as clap's value parser.
pub fn parse(value: &str) -> Result<Collect, String> {
    let (kind, app) = match value.split_once('=') {
        Some((kind, app)) => (kind, Some(app)),
        None => (value, None),
    };
    if let Some(app) = app {
        check_app(app)?;
    }
    let app = app.map(str::to_string);
    match (kind, app) {
        ("logs", Some(app)) => Ok(Collect::Logs(app)),
        ("diagnose", app) => Ok(Collect::Diagnose(app)),
        ("timeline", Some(app)) => Ok(Collect::Timeline(app)),
        ("logs" | "timeline", None) => Err(format!("{kind} needs an app: {kind}=APP")),
        _ => Err(format!("{value:?} isn't one of {KINDS}")),
    }
}

/// An app name is an identifier: it goes on a command line and into the
/// manifest unredacted.
fn check_app(app: &str) -> Result<(), String> {
    let fits = !app.is_empty()
        && !app.starts_with('-')
        && app.len() <= 128
        && app
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c));
    if fits {
        Ok(())
    } else {
        Err(format!(
            "{app:?} isn't an app name (letters, digits and -_., at most 128)"
        ))
    }
}

impl Collect {
    /// The `relish agent` command line it runs, without `relish`.
    fn words(&self, namespace: Option<&str>) -> Vec<String> {
        let mut words: Vec<&str> = vec!["agent"];
        match self {
            Collect::Logs(app) => words.extend(["logs", app.as_str()]),
            Collect::Diagnose(None) => words.push("diagnose"),
            Collect::Diagnose(Some(app)) => words.extend(["diagnose", "--app", app.as_str()]),
            Collect::Timeline(app) => words.extend(["timeline", "--app", app.as_str()]),
        }
        // `diagnose` has no namespace: it reads every one.
        if let (Some(namespace), Collect::Logs(_) | Collect::Timeline(_)) = (namespace, self) {
            words.extend(["--namespace", namespace]);
        }
        words.into_iter().map(str::to_string).collect()
    }

    /// Whether the answer's workload log lines stay in: asking for an
    /// app's logs is asking for them, so `logs=` doesn't need
    /// `--include-logs` as well.
    fn keeps_logs(&self) -> bool {
        matches!(self, Collect::Logs(_))
    }
}

/// One answer `--collect` read.
#[derive(Debug, Clone)]
pub struct Collected {
    /// The command that answered, as an agent would type it.
    pub name: String,
    /// Its envelope, before redaction.
    pub envelope: Value,
    /// Whether its workload log lines stay in the report.
    pub keep_logs: bool,
}

impl Collected {
    /// Why the command didn't answer, when it didn't.
    pub fn failure(&self) -> Option<String> {
        if self.envelope["ok"] == true {
            return None;
        }
        let code = self.envelope["error"]["code"].as_str().unwrap_or("unknown");
        Some(format!(
            "{} didn't answer ({code}); its failure is in the bundle instead",
            self.name
        ))
    }
}

/// Run each of `wanted` against `client`, in order. A command that fails,
/// because the cluster is down or the app doesn't exist, still gives its
/// failure envelope: that's evidence too.
pub async fn gather(
    client: &BunClient,
    wanted: &[Collect],
    namespace: Option<&str>,
) -> Result<Vec<Collected>, AgentError> {
    let mut collected = Vec::with_capacity(wanted.len());
    for item in wanted {
        let words = item.words(namespace);
        let name = std::iter::once("relish".to_string())
            .chain(words.iter().map(|word| shell_quote(word)))
            .collect::<Vec<_>>()
            .join(" ");
        // Through clap, so each command gets the defaults it has when an
        // agent types it.
        let options = <AgentOptions as clap::FromArgMatches>::from_arg_matches(
            &super::super::agent_command()
                .try_get_matches_from(&words)
                .map_err(|error| internal(&name, &error.to_string()))?,
        )
        .map_err(|error| internal(&name, &error.to_string()))?;
        let rendered = match &options.command {
            AgentCommand::Logs(args) => {
                logs::run_with(
                    args,
                    client,
                    unix_now(),
                    BuildInfo::current(),
                    COLLECT_MAX_BYTES,
                    &name,
                )
                .await
            }
            AgentCommand::Diagnose(args) => {
                diagnose::run_diagnose_with(args, client, COLLECT_MAX_BYTES, &name).await
            }
            AgentCommand::Timeline(args) => {
                timeline::run_with(args, client, COLLECT_MAX_BYTES, &name).await
            }
            _ => return Err(internal(&name, "not a command --collect runs")),
        };
        let envelope = serde_json::from_str(&rendered.json)
            .map_err(|error| internal(&name, &error.to_string()))?;
        collected.push(Collected {
            name,
            envelope,
            keep_logs: item.keeps_logs(),
        });
    }
    Ok(collected)
}

fn internal(name: &str, why: &str) -> AgentError {
    AgentError::new(
        ErrorCode::Internal,
        format!("--collect couldn't run {name}: {}", why.trim_end()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_kind_parses_and_a_bad_one_says_what_it_takes() {
        assert_eq!(parse("logs=payments"), Ok(Collect::Logs("payments".into())));
        assert_eq!(parse("diagnose"), Ok(Collect::Diagnose(None)));
        assert_eq!(
            parse("diagnose=payments"),
            Ok(Collect::Diagnose(Some("payments".into())))
        );
        assert_eq!(
            parse("timeline=web-2.v1"),
            Ok(Collect::Timeline("web-2.v1".into()))
        );
        assert!(parse("logs").unwrap_err().contains("logs=APP"));
        assert!(parse("timeline").unwrap_err().contains("timeline=APP"));
        assert!(parse("status").unwrap_err().contains(KINDS));
        assert!(parse("logs=").is_err());
        assert!(parse("logs=--grep=x").is_err(), "an app isn't a flag");
        assert!(parse("logs=a b").is_err());
    }

    #[test]
    fn each_kind_runs_the_command_an_agent_would_type() {
        let line = |item: Collect, namespace| item.words(namespace).join(" ");
        assert_eq!(line(Collect::Logs("web".into()), None), "agent logs web");
        assert_eq!(
            line(Collect::Logs("web".into()), Some("shop")),
            "agent logs web --namespace shop"
        );
        assert_eq!(
            line(Collect::Diagnose(None), Some("shop")),
            "agent diagnose"
        );
        assert_eq!(
            line(Collect::Diagnose(Some("web".into())), Some("shop")),
            "agent diagnose --app web"
        );
        assert_eq!(
            line(Collect::Timeline("web".into()), Some("shop")),
            "agent timeline --app web --namespace shop"
        );
    }

    /// A node whose payments app logged a token, a password and an
    /// address. Everything else it's asked answers 404.
    async fn leaky_node() -> String {
        use crate::ketchup::types::{LogEntry, LogQueryResult, LogStream};
        use axum::routing::get;
        let now = unix_now();
        let entries: Vec<LogEntry> = [
            "checkout failed: token rbrg_0123abcd refused by 10.1.2.3",
            "login failed user=bob password=logpw-hunter2",
        ]
        .iter()
        .enumerate()
        .map(|(index, line)| LogEntry {
            timestamp: now - 60 + index as u64,
            sequence: index as u64,
            instance: Some("payments-0".to_string()),
            node: Some("wolf4".to_string()),
            stream: LogStream::Stderr,
            line: line.to_string(),
        })
        .collect();
        let app = axum::Router::new()
            .route(
                "/v1/health",
                get(|| async { axum::Json(serde_json::json!({"status": "ok"})) }),
            )
            .route(
                "/v1/logs/query/{app}/{namespace}",
                get(move || {
                    let entries = entries.clone();
                    async move {
                        axum::Json(LogQueryResult {
                            entries,
                            node_count: 1,
                            warnings: Vec::new(),
                        })
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{address}")
    }

    #[tokio::test]
    async fn logs_and_a_diagnosis_are_collected_from_the_cluster() {
        let client = BunClient::new(&leaky_node().await);
        let collected = gather(
            &client,
            &[
                Collect::Logs("payments".into()),
                Collect::Diagnose(Some("payments".into())),
            ],
            None,
        )
        .await
        .unwrap();
        let names: Vec<&str> = collected.iter().map(|item| item.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "relish agent logs payments",
                "relish agent diagnose --app payments"
            ]
        );
        let logs = &collected[0];
        assert_eq!(logs.envelope["ok"], true, "{}", logs.envelope);
        assert!(logs.keep_logs);
        assert!(
            logs.envelope.to_string().contains("checkout failed"),
            "{}",
            logs.envelope
        );
        let diagnosis = &collected[1];
        assert_eq!(diagnosis.envelope["command"], "diagnose");
        assert_eq!(diagnosis.envelope["ok"], true, "{}", diagnosis.envelope);
        assert!(!diagnosis.keep_logs);
    }

    #[tokio::test]
    async fn an_unreachable_cluster_is_collected_as_its_failure() {
        let client = BunClient::new(&crate::refused_address::refused_url());
        let collected = gather(&client, &[Collect::Logs("payments".into())], None)
            .await
            .unwrap();
        assert_eq!(collected.len(), 1);
        assert_eq!(collected[0].name, "relish agent logs payments");
        assert_eq!(collected[0].envelope["error"]["code"], "unreachable");
        assert!(collected[0].keep_logs);
        let failure = collected[0].failure().unwrap();
        assert!(failure.contains("(unreachable)"), "{failure}");
    }
}
