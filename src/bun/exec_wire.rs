//! The wire protocol of a streaming exec: `GET /v1/ws/exec/{app}/{namespace}`
//! (#710).
//!
//! The request names what to run in its query string:
//!
//! ```text
//! /v1/ws/exec/web/default?command=sh&command=-c&command=ls&stdin=true&tty=true&rows=24&cols=80&instance=default__web-0
//! ```
//!
//! `command` repeats, once per argument, in order. `stdin` and `tty` default
//! to false; `rows` and `cols` only matter with `tty`; `instance` picks one
//! instance on the node, which otherwise runs the command in any running
//! instance of the app.
//!
//! Once upgraded, the socket carries two kinds of message:
//!
//! - **Binary** messages are stream data. The first byte names the stream
//!   ([`STDIN`], [`STDOUT`], [`STDERR`]) and the rest are its bytes. A
//!   terminal session has no stderr: the terminal carries both.
//! - **Text** messages are control messages, one JSON object each:
//!   [`ClientControl`] from the client, [`ServerControl`] from the node.
//!
//! The node sends `started` first, then output as the command writes it,
//! then exactly one `exit`, `not_started` or `error`, then closes. A client
//! that closes the socket, or goes away, ends the session: the node kills
//! the command.

use serde::{Deserialize, Serialize};

/// The stream byte of the command's stdin, from the client.
pub const STDIN: u8 = 0;
/// The stream byte of the command's stdout (or terminal), from the node.
pub const STDOUT: u8 = 1;
/// The stream byte of the command's stderr, from the node.
pub const STDERR: u8 = 2;

/// Largest message a client may send: a chunk of stdin with its stream
/// byte, or a control message. The node refuses a bigger one and ends the
/// session, so a session's stdin queue holds at most
/// [`crate::grill::exec_stream::STDIN_QUEUE`] of these.
pub const MAX_CLIENT_MESSAGE: usize = 64 * 1024;

/// Most stdin bytes `relish` puts in one message.
pub const STDIN_CHUNK: usize = 16 * 1024;

// `relish`'s own chunks, stream byte included, always fit.
const _: () = assert!(STDIN_CHUNK < MAX_CLIENT_MESSAGE);

/// Longest command a session takes, all arguments together, in bytes. The
/// process owner's request must hold it with room to spare.
pub const COMMAND_LIMIT: usize = 32 * 1024;

/// A control message from the client.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ClientControl {
    /// The client's terminal changed size.
    Resize {
        /// Rows (lines).
        rows: u16,
        /// Columns.
        cols: u16,
    },
    /// The client has no more stdin. Without a terminal this closes the
    /// command's stdin; a terminal session ignores it, as end of input there
    /// is the terminal's own Ctrl-D, sent as a byte.
    StdinEof,
}

/// A control message from the node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ServerControl {
    /// The command has started.
    Started {
        /// The instance it runs in.
        instance: String,
        /// The node it runs on.
        node: String,
    },
    /// The command has exited, and all its output has been sent.
    Exit {
        /// Its exit code, or `None` when a signal killed it.
        code: Option<i32>,
    },
    /// The command never started: the runtime's `exec` of it failed, so
    /// nothing of it ran (#2830). Sent instead of `exit`, after any output
    /// the runtime wrote about the failure.
    NotStarted(crate::grill::StartFailure),
    /// The session failed, or the node ended it (an idle session, a revoked
    /// token); the command has been killed.
    Error {
        /// Why, for a person.
        message: String,
    },
}

/// What the client asked a session to run, from the request's query.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionParameters {
    /// The program and its arguments.
    pub command: Vec<String>,
    /// Whether the client sends stdin.
    pub stdin: bool,
    /// A terminal of this size, or none.
    pub terminal: Option<crate::grill::exec_stream::TerminalSize>,
    /// The instance to run in, if the client named one.
    pub instance: Option<String>,
}

/// Why a session's query was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ParameterError {
    /// No `command` at all, or an empty program.
    #[error("no command to run: add one or more `command` parameters")]
    NoCommand,
    /// The command is longer than [`COMMAND_LIMIT`].
    #[error("the command is longer than {COMMAND_LIMIT} bytes")]
    CommandTooLong,
    /// A parameter this protocol doesn't have.
    #[error("unknown exec parameter {0:?}")]
    Unknown(String),
    /// A parameter whose value doesn't parse.
    #[error("exec parameter {name:?} has an invalid value {value:?}")]
    Invalid {
        /// The parameter.
        name: String,
        /// What it held.
        value: String,
    },
}

impl SessionParameters {
    /// Parse a request's query string.
    pub fn from_query(query: Option<&str>) -> Result<SessionParameters, ParameterError> {
        let mut command = Vec::new();
        let mut stdin = false;
        let mut tty = false;
        let mut rows = None;
        let mut cols = None;
        let mut instance = None;
        let mut length = 0;
        for (name, value) in url::form_urlencoded::parse(query.unwrap_or("").as_bytes()) {
            let invalid = || ParameterError::Invalid {
                name: name.to_string(),
                value: value.to_string(),
            };
            match &*name {
                "command" => {
                    length += value.len() + 1;
                    if length > COMMAND_LIMIT {
                        return Err(ParameterError::CommandTooLong);
                    }
                    command.push(value.into_owned());
                }
                "stdin" => stdin = value.parse().map_err(|_| invalid())?,
                "tty" => tty = value.parse().map_err(|_| invalid())?,
                "rows" => rows = Some(value.parse::<u16>().map_err(|_| invalid())?),
                "cols" => cols = Some(value.parse::<u16>().map_err(|_| invalid())?),
                "instance" if !value.is_empty() => instance = Some(value.into_owned()),
                "instance" => return Err(invalid()),
                _ => return Err(ParameterError::Unknown(name.into_owned())),
            }
        }
        if command.first().is_none_or(String::is_empty) {
            return Err(ParameterError::NoCommand);
        }
        let default = crate::grill::exec_stream::TerminalSize::DEFAULT;
        let terminal = tty.then(|| {
            crate::grill::exec_stream::TerminalSize {
                rows: rows.unwrap_or(default.rows),
                cols: cols.unwrap_or(default.cols),
            }
            .clamped()
        });
        Ok(SessionParameters {
            command,
            stdin,
            terminal,
            instance,
        })
    }

    /// The query string that asks for these parameters.
    pub fn to_query(&self) -> String {
        let mut query = url::form_urlencoded::Serializer::new(String::new());
        for argument in &self.command {
            query.append_pair("command", argument);
        }
        if self.stdin {
            query.append_pair("stdin", "true");
        }
        if let Some(size) = self.terminal {
            query.append_pair("tty", "true");
            query.append_pair("rows", &size.rows.to_string());
            query.append_pair("cols", &size.cols.to_string());
        }
        if let Some(instance) = &self.instance {
            query.append_pair("instance", instance);
        }
        query.finish()
    }
}

/// A binary message carrying `bytes` on `stream`.
pub fn data_message(stream: u8, bytes: &[u8]) -> Vec<u8> {
    let mut message = Vec::with_capacity(bytes.len() + 1);
    message.push(stream);
    message.extend_from_slice(bytes);
    message
}

/// The stream and bytes of a binary message, or `None` for an empty one.
pub fn split_data(message: &[u8]) -> Option<(u8, &[u8])> {
    message
        .split_first()
        .map(|(stream, bytes)| (*stream, bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::grill::exec_stream::TerminalSize;

    #[test]
    fn parameters_round_trip_through_the_query() {
        let parameters = SessionParameters {
            command: vec!["sh".into(), "-c".into(), "echo a&b=c d".into()],
            stdin: true,
            terminal: Some(TerminalSize {
                rows: 50,
                cols: 132,
            }),
            instance: Some("default__web-1".into()),
        };
        let query = parameters.to_query();
        assert_eq!(
            SessionParameters::from_query(Some(&query)).unwrap(),
            parameters
        );
    }

    #[test]
    fn a_bare_command_has_no_stdin_and_no_terminal() {
        let parameters = SessionParameters::from_query(Some("command=ls")).unwrap();
        assert_eq!(parameters.command, vec!["ls"]);
        assert!(!parameters.stdin);
        assert_eq!(parameters.terminal, None);
        assert_eq!(parameters.instance, None);
    }

    #[test]
    fn a_terminal_without_a_size_is_24_by_80_and_sizes_are_clamped() {
        let parameters = SessionParameters::from_query(Some("command=sh&tty=true")).unwrap();
        assert_eq!(parameters.terminal, Some(TerminalSize::DEFAULT));
        let parameters =
            SessionParameters::from_query(Some("command=sh&tty=true&rows=0&cols=65535")).unwrap();
        assert_eq!(
            parameters.terminal,
            Some(TerminalSize {
                rows: 1,
                cols: crate::grill::exec_stream::MAX_TERMINAL_SIDE
            })
        );
    }

    #[test]
    fn bad_queries_are_refused() {
        for (query, error) in [
            (None, ParameterError::NoCommand),
            (Some("stdin=true"), ParameterError::NoCommand),
            (Some("command="), ParameterError::NoCommand),
            (
                Some("command=ls&shell=bash"),
                ParameterError::Unknown("shell".into()),
            ),
            (
                Some("command=ls&tty=yes"),
                ParameterError::Invalid {
                    name: "tty".into(),
                    value: "yes".into(),
                },
            ),
            (
                Some("command=ls&rows=-1"),
                ParameterError::Invalid {
                    name: "rows".into(),
                    value: "-1".into(),
                },
            ),
            (
                Some("command=ls&instance="),
                ParameterError::Invalid {
                    name: "instance".into(),
                    value: String::new(),
                },
            ),
        ] {
            assert_eq!(
                SessionParameters::from_query(query),
                Err(error),
                "{query:?}"
            );
        }
        let long = format!("command={}", "x".repeat(COMMAND_LIMIT + 1));
        assert_eq!(
            SessionParameters::from_query(Some(&long)),
            Err(ParameterError::CommandTooLong)
        );
    }

    #[test]
    fn control_messages_are_tagged_json() {
        assert_eq!(
            serde_json::to_string(&ClientControl::Resize { rows: 3, cols: 4 }).unwrap(),
            r#"{"type":"resize","rows":3,"cols":4}"#
        );
        assert_eq!(
            serde_json::from_str::<ClientControl>(r#"{"type":"stdin_eof"}"#).unwrap(),
            ClientControl::StdinEof
        );
        assert!(serde_json::from_str::<ClientControl>(r#"{"type":"exec"}"#).is_err());
        assert!(
            serde_json::from_str::<ClientControl>(r#"{"type":"resize","rows":1,"cols":2,"x":3}"#)
                .is_err()
        );
        assert_eq!(
            serde_json::to_string(&ServerControl::Exit { code: Some(3) }).unwrap(),
            r#"{"type":"exit","code":3}"#
        );
        assert_eq!(
            serde_json::to_string(&ServerControl::Exit { code: None }).unwrap(),
            r#"{"type":"exit","code":null}"#
        );
        let missing = ServerControl::NotStarted(crate::grill::StartFailure::from_errno(2));
        let text = serde_json::to_string(&missing).unwrap();
        assert_eq!(
            text,
            r#"{"type":"not_started","errno":2,"reason":"No such file or directory"}"#
        );
        assert_eq!(
            serde_json::from_str::<ServerControl>(&text).unwrap(),
            missing
        );
    }

    #[test]
    fn data_messages_carry_their_stream_first() {
        let message = data_message(STDERR, b"oops");
        assert_eq!(message, b"\x02oops");
        assert_eq!(split_data(&message), Some((STDERR, &b"oops"[..])));
        assert_eq!(split_data(b""), None);
        assert_eq!(split_data(&[STDIN]), Some((STDIN, &b""[..])));
    }
}
