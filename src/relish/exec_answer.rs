//! What `relish exec -o json` prints: the agent envelope, for an answer and
//! for a failure alike (#2815).
//!
//! A command that ran is an answer whatever its exit code, because the code
//! is the command's own: `ok` is `true` and the code is `data.exit_code`.
//! Anything that stopped the command from running (no running instance, a
//! refused token, a node out of reach, flags that can't go together) is
//! `ok: false` with an `error.code` from the envelope's closed list. So is
//! a command the node couldn't start at all (#2830): nothing of it ran, so
//! its runtime's exit code isn't an answer, and relish exits 127 or 126 as
//! a shell would.

use serde::Serialize;

use super::agent::envelope::{AgentError, BuildInfo, CommandName, Envelope, ErrorCode};
use super::output::OutputFormat;
use super::{CommandOutcome, RelishError};
use crate::grill::StartFailure;

/// The envelope for a command that ran: `data` is what it ran and printed.
pub fn answered<T>(report: T, build: BuildInfo) -> Envelope<T> {
    Envelope::answered(CommandName::Exec, build, report)
}

/// The envelope for an exec that couldn't run its command.
pub fn failed(error: AgentError, build: BuildInfo) -> Envelope<()> {
    Envelope::failed(CommandName::Exec, build, error)
}

/// Why `relish exec` couldn't run the command, for the envelope: the
/// node's own sentence rather than its JSON, and what to try next when the
/// envelope's general mapping has nothing to say.
pub fn failure(error: RelishError, app: &str, namespace: &str) -> AgentError {
    let error = super::lease_cmd::plain_error(error);
    let mut agent_error = AgentError::from(&error);
    if agent_error.hint.is_none() {
        agent_error.hint = match agent_error.code {
            ErrorCode::NotFound => Some(format!(
                "relish apps {app}{} lists its instances and their states",
                namespace_flag(namespace)
            )),
            ErrorCode::Forbidden => Some(
                "relish exec takes a Deployer token, with `exec` permission on the app when \
                 the token has a permission block"
                    .to_string(),
            ),
            _ => None,
        };
    }
    agent_error
}

/// The sentence for a command the node couldn't start (#2830), in a
/// shell's words where a shell has them (#2816): `program` is the
/// command's first word.
pub fn start_failure_message(program: &str, failure: &StartFailure) -> String {
    if failure.not_found() {
        format!("command not found in the instance: {program}")
    } else if failure.errno == Some(nix::libc::EACCES) {
        format!(
            "command not executable in the instance: {program} ({})",
            failure.reason
        )
    } else {
        format!("the instance couldn't start {program}: {}", failure.reason)
    }
}

/// The envelope's error for a command the node couldn't start:
/// `command_not_found` when it isn't there, `api` for the rest. Nothing of
/// the command ran, so there's no exit code of its own to report. A
/// missing command has its own code rather than `not_found`, which means
/// no running instance: an agent fixes one by checking the app, the other
/// by checking the command.
pub fn start_failure(program: &str, failure: &StartFailure) -> AgentError {
    let message = start_failure_message(program, failure);
    if failure.not_found() {
        return AgentError::new(ErrorCode::CommandNotFound, message).with_hint(
            "the command runs with the app's own PATH: check its name, or give its full path",
        );
    }
    let error = AgentError::new(ErrorCode::Api, message);
    if failure.errno == Some(nix::libc::EACCES) {
        return error.with_hint("the file needs execute permission in the instance");
    }
    error
}

/// Print a command the node couldn't start as a failed envelope in
/// `output`, and exit as a shell would: 127 for a command that isn't
/// there, 126 for one that can't run.
pub fn print_start_failure(
    program: &str,
    failure: &StartFailure,
    output: OutputFormat,
) -> Result<CommandOutcome, RelishError> {
    print(
        &failed(start_failure(program, failure), BuildInfo::current()),
        output,
    )?;
    Ok(CommandOutcome::Exited(failure.shell_exit_code()))
}

/// The refusal for `-i` or `-t` under `-o json` or `-o yaml`, or `None`
/// when neither is set. The structured form runs the command once, with no
/// stdin and no terminal, and answers when it exits; a session streams.
pub fn session_refusal(
    app: &str,
    namespace: &str,
    stdin: bool,
    tty: bool,
    output: OutputFormat,
) -> Option<AgentError> {
    let format = match output {
        OutputFormat::Human => return None,
        OutputFormat::Json => "json",
        OutputFormat::Yaml => "yaml",
    };
    let namespace = namespace_flag(namespace);
    let (message, hint) = if tty {
        (
            format!(
                "-o {format} can't hold a terminal session: -t streams to your terminal, \
                 and -o {format} answers once, when the command exits"
            ),
            format!(
                "drop -t and -i for the one-shot answer, or drop -o {format} for a shell: \
                 relish exec -it {app}{namespace} -- sh"
            ),
        )
    } else if stdin {
        (
            format!(
                "-o {format} runs the command once, with no stdin to send it; -i is for a \
                 session"
            ),
            format!(
                "drop -i for the one-shot answer, or drop -o {format} to pipe your stdin: \
                 relish exec -i {app}{namespace} -- COMMAND"
            ),
        )
    } else {
        return None;
    };
    Some(AgentError::new(ErrorCode::Usage, message).with_hint(hint))
}

/// Print `error` as a failed envelope in `output`, and exit with the
/// envelope's status: 2 for usage, 3 for a cluster out of reach, 4 for a
/// refusal, 5 for the rest.
pub fn print_failure(
    error: AgentError,
    output: OutputFormat,
) -> Result<CommandOutcome, RelishError> {
    let envelope = failed(error, BuildInfo::current());
    print(&envelope, output)?;
    Ok(CommandOutcome::Exited(envelope.exit_status().code()))
}

/// Print `envelope` in `output`: pretty JSON, or YAML.
pub fn print<T: Serialize>(envelope: &T, output: OutputFormat) -> Result<(), RelishError> {
    match output {
        OutputFormat::Yaml => print!(
            "{}",
            yaml_serde::to_string(envelope).map_err(RelishError::SerialiseYaml)?
        ),
        OutputFormat::Json | OutputFormat::Human => println!(
            "{}",
            serde_json::to_string_pretty(envelope).map_err(RelishError::SerialiseJson)?
        ),
    }
    Ok(())
}

/// ` --namespace NS` for a command line, or nothing for `default`.
fn namespace_flag(namespace: &str) -> String {
    if namespace == "default" {
        String::new()
    } else {
        format!(" --namespace {namespace}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relish::UnreachableCause;

    fn fixture_build() -> BuildInfo {
        BuildInfo {
            version: "0.3.6".to_string(),
            commit: Some("a1b2c3d4e5f60718293a4b5c6d7e8f9012345678".to_string()),
            dirty: None,
            source_digest: None,
        }
    }

    fn json<T: Serialize>(envelope: &Envelope<T>) -> String {
        serde_json::to_string_pretty(envelope).unwrap()
    }

    fn failure_json(error: RelishError) -> (String, u8) {
        let envelope = failed(failure(error, "web", "default"), fixture_build());
        (json(&envelope), envelope.exit_status().code())
    }

    /// A command that ran is an answer whatever its exit code: `ok` is
    /// `true`, and the report, unchanged, is `data`.
    #[test]
    fn a_command_that_ran_and_failed_is_still_an_answer() {
        let command = ["test".to_string(), "-f".to_string(), "/ready".to_string()];
        let report = crate::relish::commands::ExecReport::new(
            "web",
            "default",
            &command,
            "default__web-0",
            "node-1",
            1,
            "",
        );
        let envelope = answered(report, fixture_build());
        insta::assert_snapshot!(json(&envelope));
    }

    /// No node relish reached runs the app: a typo, the wrong namespace, a
    /// stopped app. relish finds that out before it asks any node to exec.
    #[test]
    fn no_running_instance_anywhere_is_not_found() {
        let (envelope, exit) = failure_json(RelishError::ApiError {
            status: 404,
            body: "no running instance of default/web on any reachable node; \
                   `relish apps web --namespace default` shows where it's placed and why"
                .to_string(),
        });
        insta::assert_snapshot!(envelope);
        assert_eq!(exit, 5);
    }

    /// The node asked has no running instance (#2764): its sentence (#2813)
    /// is the message, not the JSON it came in.
    #[test]
    fn a_node_without_the_instance_is_not_found_in_its_own_words() {
        let (envelope, exit) = failure_json(RelishError::ApiError {
            status: 404,
            body: r#"{"error":"no running instance of app \"web\" in namespace \"default\" on node \"node-1\"; it's placed on node-2 (relish exec finds the node for you)"}"#.to_string(),
        });
        insta::assert_snapshot!(envelope);
        assert_eq!(exit, 5);
    }

    /// A read-only token, or one whose permission block lacks `exec`.
    #[test]
    fn a_refused_token_is_forbidden() {
        let (envelope, exit) = failure_json(RelishError::ApiError {
            status: 403,
            body: "insufficient permissions: requires deployer role".to_string(),
        });
        insta::assert_snapshot!(envelope);
        assert_eq!(exit, 4);
    }

    /// Nothing listens where the context points.
    #[test]
    fn a_refused_connection_is_unreachable() {
        let (envelope, exit) = failure_json(RelishError::AgentUnreachable {
            endpoint: "https://127.0.0.1:9117".to_string(),
            cause: UnreachableCause::Refused,
        });
        insta::assert_snapshot!(envelope);
        assert_eq!(exit, 3);
    }

    /// A name the API couldn't hold, refused before any request.
    #[test]
    fn a_bad_argument_is_a_usage_error() {
        let (envelope, exit) = failure_json(RelishError::InvalidName {
            kind: crate::relish::client::NameKind::App,
            name: "Web App".to_string(),
        });
        insta::assert_snapshot!(envelope);
        assert_eq!(exit, 2);
    }

    /// A node whose runtime couldn't start the command at all answers 500
    /// with the reason. (A node that runs it through a process owner
    /// answers with a start failure instead, as the tests above show.)
    #[test]
    fn a_command_the_node_could_not_start_is_an_api_failure() {
        let (envelope, exit) = failure_json(RelishError::ApiError {
            status: 500,
            body: r#"{"error":"container default__web-0 failed to start: exec failed: No such file or directory (os error 2)"}"#.to_string(),
        });
        insta::assert_snapshot!(envelope);
        assert_eq!(exit, 5);
    }

    /// A command that isn't in the instance never ran, so it isn't an
    /// answer: `ok: false`, `command_not_found`, in a shell's words, and
    /// relish exits 127 as a shell would (#2830, #2816). Its own code, not
    /// `not_found`, which says there's no running instance: the fix for one
    /// is the command's name, for the other the app.
    #[test]
    fn a_command_not_in_the_instance_is_not_found_and_exits_127() {
        let failure = crate::grill::StartFailure::from_errno(nix::libc::ENOENT);
        let error = start_failure("nosuchcmd", &failure);
        assert_eq!(error.code, ErrorCode::CommandNotFound);
        let envelope = failed(error, fixture_build());
        insta::assert_snapshot!(json(&envelope));
        assert_eq!(failure.shell_exit_code(), 127);
    }

    /// A file that's there but can't be run: `ok: false`, exit 126.
    #[test]
    fn a_command_the_instance_cannot_run_is_a_failure_and_exits_126() {
        let failure = crate::grill::StartFailure::from_errno(nix::libc::EACCES);
        let error = start_failure("/srv/run.sh", &failure);
        let envelope = failed(error, fixture_build());
        insta::assert_snapshot!(json(&envelope));
        assert_eq!(failure.shell_exit_code(), 126);
    }

    /// A runtime that failed before it reached `exec` has no errno; its
    /// own reason is the message.
    #[test]
    fn a_start_failure_without_an_errno_says_the_runtimes_reason() {
        let failure = crate::grill::StartFailure {
            errno: None,
            reason: "cannot join workload cgroup: Permission denied".to_string(),
        };
        assert_eq!(
            start_failure_message("env", &failure),
            "the instance couldn't start env: cannot join workload cgroup: Permission denied"
        );
        assert_eq!(failure.shell_exit_code(), 126);
    }

    /// `-o json -i`: no stdin in the one-shot form, said plainly, with the
    /// command that does pipe stdin.
    #[test]
    fn stdin_under_json_is_refused_as_usage() {
        let refusal = session_refusal("web", "default", true, false, OutputFormat::Json).unwrap();
        let envelope = failed(refusal, fixture_build());
        insta::assert_snapshot!(json(&envelope));
        assert_eq!(envelope.exit_status().code(), 2);
    }

    /// `-o json -t` (and `-it`): a terminal session can't be one answer.
    #[test]
    fn a_terminal_under_json_is_refused_as_usage() {
        let refusal = session_refusal("web", "shop", true, true, OutputFormat::Json).unwrap();
        let envelope = failed(refusal, fixture_build());
        insta::assert_snapshot!(json(&envelope));
        assert_eq!(envelope.exit_status().code(), 2);
        assert_eq!(
            session_refusal("web", "shop", false, true, OutputFormat::Yaml)
                .unwrap()
                .message,
            "-o yaml can't hold a terminal session: -t streams to your terminal, and -o yaml \
             answers once, when the command exits"
        );
    }

    /// Without -i and -t there's nothing to refuse, and a person's exec is
    /// a session anyway.
    #[test]
    fn only_a_session_under_structured_output_is_refused() {
        assert!(session_refusal("web", "default", false, false, OutputFormat::Json).is_none());
        assert!(session_refusal("web", "default", true, true, OutputFormat::Human).is_none());
    }
}
