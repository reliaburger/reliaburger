//! What `relish` says about a command it doesn't know.
//!
//! clap answers an unknown subcommand with "a similar subcommand exists" and
//! picks the closest name, whatever that command does. For `relish apps`,
//! before that command existed, the closest was `apply`, so a read-only
//! agent's natural guess was pointed straight at a write (#1093). Here we
//! keep clap's suggestions only when they read, and otherwise point at the
//! command to start from.
//!
//! The rule is the same for a human and an agent, because relish can't tell
//! them apart: an agent may run the plain CLI and read the same stderr. A
//! typo of a mutating command (`relish aply`) therefore gets no suggestion,
//! just the pointer to `--help`.
//!
//! Agents also guess commands from kubectl (`relish get app web`) or by
//! mirroring one family in the other (`relish agent apps`). clap's closest
//! name was wrong for two of those: `faults` got `audit` and `versions` got
//! `verify` (#2828). Those guesses get the exact command that does what was
//! meant, worked out from the words typed. They're suggestions, not
//! aliases: a second vocabulary would have to be documented, and `-n` or
//! `-o yaml` would then have to mean what kubectl means.

use clap::error::{ContextKind, ContextValue, ErrorKind};

/// Top-level commands that only read: neither the command nor any of its
/// subcommands changes the cluster or the files on this machine. A command
/// missing from here is never suggested, so a new one is safe by default.
pub const READ_ONLY_COMMANDS: &[&str] = &[
    "apps",
    "audit",
    "batch-status",
    "compile",
    "diff",
    "events",
    "help",
    "history",
    "inspect",
    "jobs",
    "lint",
    "logs",
    "logs-search",
    "manual",
    "metrics",
    "nodes",
    "path",
    "resolve",
    "routes",
    "status",
    "timeline",
    "top",
    "verify",
    "wtf",
    "agent",
];

/// `relish agent` commands that only read. `report`, `patch` and `setup`
/// post, build or write files, so they are left out.
pub const READ_ONLY_AGENT_COMMANDS: &[&str] = &[
    "context",
    "diagnose",
    "explain",
    // TODO(#2845): `fault inject` arrives with the agent fault grant; then
    // the `fault` family isn't read-only and the hint mustn't call it so.
    "fault",
    "guide",
    "help",
    "logs",
    "manual",
    "schema",
    "source",
    "spec",
    "timeline",
    "upgrade-check",
    "verify",
    "version",
];

/// Subcommand names that only read wherever they appear, such as
/// `relish council status` or `relish batch results`.
pub const READ_ONLY_SUBCOMMANDS: &[&str] = &[
    "backups", "grep", "help", "list", "logs", "results", "search", "show", "status", "tree",
    "watch",
];

/// Where in the command tree an unknown subcommand was typed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Level {
    /// `relish <unknown>`.
    Top,
    /// `relish agent <unknown>`.
    Agent,
    /// Under any other command, such as `relish council <unknown>`.
    Nested,
}

impl Level {
    fn read_only(self) -> &'static [&'static str] {
        match self {
            Level::Top => READ_ONLY_COMMANDS,
            Level::Agent => READ_ONLY_AGENT_COMMANDS,
            Level::Nested => READ_ONLY_SUBCOMMANDS,
        }
    }

    /// Where to start when nothing read-only is close to what was typed.
    fn start_here(self) -> Option<&'static str> {
        match self {
            Level::Top => Some("relish status"),
            Level::Agent => Some("relish agent context"),
            Level::Nested => None,
        }
    }
}

/// Rewrite clap's answer to an unknown subcommand so that it never suggests
/// a command that changes anything. `args` are the command line without the
/// program name.
///
/// Returns the lead for a `relish agent` usage hint: "did you mean ...?"
/// with the read-only suggestions, or where to start when there are none.
/// Returns `None`, and leaves `error` alone, for any other error.
pub fn keep_read_only_suggestions(error: &mut clap::Error, args: &[String]) -> Option<String> {
    if error.kind() != ErrorKind::InvalidSubcommand {
        return None;
    }
    let unknown = match error.get(ContextKind::InvalidSubcommand) {
        Some(ContextValue::String(unknown)) => unknown.clone(),
        _ => return None,
    };
    let level = level_of(args, &unknown);
    if let Some(exact) = exact_command(level, &unknown, &words_after(args, &unknown)) {
        error.remove(ContextKind::SuggestedSubcommand);
        add_tip(
            error,
            &format!(
                "relish has no `{unknown}` here: `{}` {}",
                exact.run, exact.does
            ),
        );
        return Some(format!("did you mean {} ({})?", exact.run, exact.does));
    }
    let parent = parent_command(args, &unknown);
    let suggested: Vec<String> = match error.get(ContextKind::SuggestedSubcommand) {
        Some(ContextValue::Strings(names)) => names.clone(),
        Some(ContextValue::String(name)) => vec![name.clone()],
        _ => Vec::new(),
    };
    let kept: Vec<String> = suggested
        .into_iter()
        .filter(|name| level.read_only().contains(&name.as_str()))
        .collect();

    if kept.is_empty() {
        error.remove(ContextKind::SuggestedSubcommand);
        if let Some(start) = level.start_here() {
            add_tip(
                error,
                &format!("`{start}` is the place to start; `{parent} --help` lists every command"),
            );
            return Some(format!("start with {start};"));
        }
        return None;
    }
    let lead = kept
        .iter()
        .map(|name| format!("{parent} {name}"))
        .collect::<Vec<_>>()
        .join(", ");
    error.insert(
        ContextKind::SuggestedSubcommand,
        ContextValue::Strings(kept),
    );
    Some(format!("did you mean {lead}?"))
}

/// The command that does what a guessed one meant.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Exact {
    /// The command line, with the name typed when there was one.
    run: String,
    /// What it shows.
    does: &'static str,
}

/// Nouns kubectl takes after `get` or `describe` that mean an app here.
const APP_NOUNS: &[&str] = &[
    "app",
    "apps",
    "deploy",
    "deploys",
    "deployment",
    "deployments",
    "pod",
    "pods",
    "service",
    "services",
    "svc",
];

/// Verbs agents put between a noun and its name, as in `app show web`.
const VERBS: &[&str] = &["show", "get", "describe", "info", "status", "inspect"];

/// The exact command for a guess agents make, if `unknown` is one. `after`
/// is the command line after the unknown word.
fn exact_command(level: Level, unknown: &str, after: &[&str]) -> Option<Exact> {
    let words: Vec<&str> = after
        .iter()
        .copied()
        .filter(|word| !word.starts_with('-'))
        .collect();
    // The first word that isn't a verb: the name in `app show web`.
    let name = |words: &[&str]| -> Option<String> {
        words
            .iter()
            .find(|word| !VERBS.contains(word))
            .map(|word| crate::relish::agent::shell_quote(word))
    };
    let exact = |run: String, does: &'static str| Some(Exact { run, does });
    match (level, unknown) {
        (Level::Top, "get" | "describe") => match words.split_first() {
            Some((noun, rest)) if APP_NOUNS.contains(noun) => match name(rest) {
                Some(app) => exact(format!("relish agent spec {app}"), "the app's settings"),
                None => exact("relish apps".to_string(), "every app"),
            },
            Some((&("node" | "nodes"), _)) => exact("relish nodes".to_string(), "every node"),
            Some((&("event" | "events"), _)) => {
                exact("relish events".to_string(), "the cluster's events")
            }
            _ => exact("relish apps".to_string(), "every app"),
        },
        (Level::Top, "app") => match name(&words) {
            Some(app) => exact(format!("relish apps {app}"), "its instances"),
            None => exact("relish apps".to_string(), "every app"),
        },
        (Level::Top, "node") => exact("relish nodes".to_string(), "every node"),
        (Level::Top, "versions" | "version") => exact(
            "relish nodes".to_string(),
            "each node with the version it runs",
        ),
        (Level::Top, "faults") => exact("relish fault list".to_string(), "the active faults"),
        (Level::Top, "deploys" | "deployments") => match name(&words) {
            Some(app) => exact(format!("relish history {app}"), "its deploys"),
            None => exact(
                "relish timeline".to_string(),
                "what changed, deploys included",
            ),
        },
        (Level::Top, "explain" | "diagnose" | "context" | "spec") => {
            let mut run = vec![format!("relish agent {unknown}")];
            run.extend(
                after
                    .iter()
                    .map(|word| crate::relish::agent::shell_quote(word)),
            );
            exact(run.join(" "), "an agent command")
        }
        (Level::Agent, "apps" | "app") => match name(&words) {
            Some(app) => exact(format!("relish apps {app} -o json"), "its instances"),
            None => exact("relish apps -o json".to_string(), "every app"),
        },
        (Level::Agent, "nodes" | "node") => exact("relish nodes -o json".to_string(), "every node"),
        (Level::Agent, "status") => exact(
            "relish agent context".to_string(),
            "the cluster's status and findings",
        ),
        (Level::Agent, "deploys" | "deployments" | "history" | "events") => match name(&words) {
            Some(app) => exact(
                format!("relish agent timeline --app {app}"),
                "what changed it, deploys included",
            ),
            None => exact(
                "relish agent timeline".to_string(),
                "what changed, deploys included",
            ),
        },
        (Level::Agent, "faults" | "fault") => {
            exact("relish fault list -o json".to_string(), "the active faults")
        }
        (Level::Agent, "get" | "describe" | "config" | "env") => match name(&words) {
            Some(app) => exact(format!("relish agent spec {app}"), "the app's settings"),
            None => exact("relish agent spec APP".to_string(), "an app's settings"),
        },
        (Level::Agent, "versions") => exact(
            "relish agent version".to_string(),
            "this binary's version; `relish nodes` has each node's",
        ),
        _ => None,
    }
}

/// The arguments after the unknown word, flags included.
fn words_after<'a>(args: &'a [String], unknown: &str) -> Vec<&'a str> {
    let words = positional_words(args);
    let level_index = words.iter().position(|word| *word == unknown);
    let Some(position) = level_index.and_then(|_| args.iter().position(|arg| arg == unknown))
    else {
        return Vec::new();
    };
    args[position + 1..].iter().map(String::as_str).collect()
}

/// Add a "tip:" line to the error, after any clap already gave.
fn add_tip(error: &mut clap::Error, tip: &str) {
    let mut tips = match error.get(ContextKind::Suggested) {
        Some(ContextValue::StyledStrs(tips)) => tips.clone(),
        _ => Vec::new(),
    };
    tips.push(tip.to_string().into());
    error.insert(ContextKind::Suggested, ContextValue::StyledStrs(tips));
}

/// The words of `args` that are neither flags nor a global flag's value.
fn positional_words(args: &[String]) -> Vec<&str> {
    let mut words = Vec::new();
    let mut skip_value = false;
    for arg in args {
        if skip_value {
            skip_value = false;
            continue;
        }
        if super::agent::VALUE_FLAGS.contains(&arg.as_str()) {
            skip_value = true;
            continue;
        }
        if !arg.starts_with('-') {
            words.push(arg.as_str());
        }
    }
    words
}

fn level_of(args: &[String], unknown: &str) -> Level {
    match positional_words(args).as_slice() {
        [first, ..] if *first == unknown => Level::Top,
        ["agent", second, ..] if *second == unknown => Level::Agent,
        _ => Level::Nested,
    }
}

/// The command the unknown word was typed under, as `relish council`.
fn parent_command(args: &[String], unknown: &str) -> String {
    let words = positional_words(args);
    let before = words
        .iter()
        .position(|word| *word == unknown)
        .unwrap_or(words.len());
    let mut parent = vec!["relish"];
    parent.extend(&words[..before]);
    parent.join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cli() -> clap::Command {
        clap::Command::new("relish")
            .subcommand(clap::Command::new("apply"))
            .subcommand(clap::Command::new("status"))
            .subcommand(
                clap::Command::new("agent")
                    .subcommand(clap::Command::new("context"))
                    .subcommand(clap::Command::new("report")),
            )
            .subcommand(
                clap::Command::new("council")
                    .subcommand(clap::Command::new("status"))
                    .subcommand(clap::Command::new("recover")),
            )
    }

    /// Parse `line` against the small CLI and answer the error it gives.
    fn answer(line: &[&str]) -> (String, Option<String>) {
        let mut error = cli().try_get_matches_from(line).unwrap_err();
        let args: Vec<String> = line[1..].iter().map(|arg| arg.to_string()).collect();
        let lead = keep_read_only_suggestions(&mut error, &args);
        (error.render().to_string(), lead)
    }

    #[test]
    fn a_word_closest_to_a_mutating_command_suggests_where_to_start() {
        let (text, lead) = answer(&["relish", "appy"]);
        assert!(!text.contains("'apply'"), "{text}");
        assert!(
            text.contains("`relish status` is the place to start"),
            "{text}"
        );
        assert_eq!(lead.as_deref(), Some("start with relish status;"));
    }

    #[test]
    fn a_typo_of_a_read_only_command_still_suggests_it() {
        let (text, lead) = answer(&["relish", "statsu"]);
        assert!(
            text.contains("a similar subcommand exists: 'status'"),
            "{text}"
        );
        assert_eq!(lead.as_deref(), Some("did you mean relish status?"));
    }

    #[test]
    fn a_typo_of_a_mutating_command_gets_no_suggestion() {
        let (text, _) = answer(&["relish", "aply"]);
        assert!(!text.contains("'apply'"), "{text}");
        assert!(text.contains("--help` lists every command"), "{text}");
    }

    #[test]
    fn under_agent_only_read_only_agent_commands_are_suggested() {
        let (text, lead) = answer(&["relish", "agent", "contxt"]);
        assert!(text.contains("'context'"), "{text}");
        assert_eq!(lead.as_deref(), Some("did you mean relish agent context?"));
        let (text, lead) = answer(&["relish", "agent", "reprt"]);
        assert!(!text.contains("'report'"), "{text}");
        assert_eq!(lead.as_deref(), Some("start with relish agent context;"));
    }

    #[test]
    fn under_another_command_only_read_only_verbs_are_suggested() {
        let (text, _) = answer(&["relish", "council", "statsu"]);
        assert!(text.contains("'status'"), "{text}");
        let (text, lead) = answer(&["relish", "council", "recovr"]);
        assert!(!text.contains("'recover'"), "{text}");
        assert_eq!(lead, None);
    }

    /// What each guess the agent benchmark saw (#2828) is answered with.
    #[test]
    fn snapshot_of_the_exact_commands_for_guesses() {
        let guesses: &[(Level, &str, &[&str])] = &[
            (
                Level::Top,
                "get",
                &["app", "reports", "-n", "default", "-o", "yaml"],
            ),
            (Level::Top, "get", &["nodes"]),
            (Level::Top, "describe", &["pod", "web-0"]),
            (Level::Top, "app", &["show", "billing"]),
            (Level::Top, "node", &["gym-1"]),
            (Level::Top, "versions", &[]),
            (Level::Top, "faults", &[]),
            (Level::Top, "deploys", &["web"]),
            (Level::Top, "explain", &["--placement", "ledger"]),
            (Level::Agent, "apps", &[]),
            (Level::Agent, "apps", &["web"]),
            (Level::Agent, "nodes", &[]),
            (Level::Agent, "status", &[]),
            (Level::Agent, "deploys", &["web"]),
            (Level::Agent, "faults", &[]),
            (Level::Agent, "get", &["web"]),
            (Level::Agent, "versions", &[]),
            (Level::Nested, "faults", &[]),
        ];
        let table: Vec<String> = guesses
            .iter()
            .map(|(level, unknown, after)| {
                let answer = exact_command(*level, unknown, after)
                    .map(|exact| format!("{} ({})", exact.run, exact.does))
                    .unwrap_or_else(|| "none".to_string());
                format!("{level:?} {unknown} {}: {answer}", after.join(" "))
            })
            .collect();
        insta::assert_snapshot!(table.join("\n"));
    }

    #[test]
    fn other_errors_are_left_alone() {
        let mut error = cli()
            .try_get_matches_from(["relish", "status", "--bogus"])
            .unwrap_err();
        let before = error.render().to_string();
        assert_eq!(keep_read_only_suggestions(&mut error, &[]), None);
        assert_eq!(error.render().to_string(), before);
    }
}
