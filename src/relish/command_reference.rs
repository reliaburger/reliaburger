//! The manual's "Every relish command" section, rendered from the CLI.
//!
//! The clap definitions in `src/bin/relish.rs` are the one source of truth
//! for relish's commands and their one-line help. This module walks that
//! command tree and writes it out as Markdown, grouped by what an operator is
//! trying to do, with each group linking to the manual chapter that explains
//! it properly. A test in the relish binary compares the result with the
//! marked region of [`REFERENCE_CHAPTER`], so the list can't drift from the
//! CLI.

use std::fmt::Write as _;

use clap::{Arg, ArgAction, Command};

use super::released_cli::ReleasedCli;

/// The manual chapter that holds the generated list, from the repository root.
pub const REFERENCE_CHAPTER: &str = "docs/manual/13_reference.md";

/// Opens the generated region of [`REFERENCE_CHAPTER`].
pub const START_MARKER: &str = "<!-- relish-commands:start -->";

/// Closes the generated region of [`REFERENCE_CHAPTER`].
pub const END_MARKER: &str = "<!-- relish-commands:end -->";

/// The command that rewrites the region, quoted in every staleness failure.
pub const REGENERATE_COMMAND: &str = "make reference-commands";

/// A manual chapter a group of commands links to.
#[derive(Debug, Clone, Copy)]
pub struct Guide {
    /// Link text.
    pub label: &'static str,
    /// Path relative to [`REFERENCE_CHAPTER`]'s directory, `docs/manual`.
    pub path: &'static str,
}

/// A set of top-level commands that belong together in the reference.
#[derive(Debug, Clone, Copy)]
pub struct CommandGroup {
    /// Heading shown above the commands.
    pub title: &'static str,
    /// Chapters to read for depth.
    pub guides: &'static [Guide],
    /// Top-level command names, in display order.
    pub commands: &'static [&'static str],
}

/// Every visible top-level relish command, grouped for the reference.
///
/// A new command must be added here, or the reference test fails and says so.
pub const GROUPS: &[CommandGroup] = &[
    CommandGroup {
        title: "Set up and run a cluster",
        guides: &[
            Guide {
                label: "getting started",
                path: "00_getting-started.md",
            },
            Guide {
                label: "cluster basics",
                path: "02_cluster-basics.md",
            },
        ],
        commands: &[
            "setup",
            "local",
            "init",
            "cluster",
            "image",
            "machines",
            "netboot",
            "os",
            "join",
            "join-token",
            "nodes",
            "move",
            "council",
            "cordon",
            "drain",
            "uncordon",
            "decommission-node",
            "uninstall",
        ],
    },
    CommandGroup {
        title: "Deploy and manage apps",
        guides: &[
            Guide {
                label: "deploy an app",
                path: "01_deploy-an-app.md",
            },
            Guide {
                label: "writing a controller",
                path: "15_writing-a-controller.md",
            },
        ],
        commands: &[
            "apply",
            "status",
            "apps",
            "inspect",
            "exec",
            "deploy",
            "cancel-deploy",
            "history",
            "rollback",
            "scale",
            "set",
            "stop",
            "delete",
            "release",
            "batch",
            "run",
            "batch-status",
            "jobs",
        ],
    },
    CommandGroup {
        title: "Work with config files",
        guides: &[
            Guide {
                label: "deploy an app",
                path: "01_deploy-an-app.md",
            },
            Guide {
                label: "coming from Kubernetes",
                path: "09_kubernetes.md",
            },
        ],
        commands: &["lint", "fmt", "compile", "diff", "import", "export"],
    },
    CommandGroup {
        title: "Networking",
        guides: &[Guide {
            label: "networking and ingress",
            path: "03_networking.md",
        }],
        commands: &["resolve", "routes", "port-forward", "acme", "addresses"],
    },
    CommandGroup {
        title: "Watch what's running",
        guides: &[Guide {
            label: "observability",
            path: "04_observability.md",
        }],
        commands: &[
            "tui",
            "dashboard",
            "top",
            "metrics",
            "logs",
            "logs-export",
            "logs-search",
            "events",
            "timeline",
        ],
    },
    CommandGroup {
        title: "Diagnose and test",
        guides: &[Guide {
            label: "diagnostics",
            path: "07_diagnostics.md",
        }],
        commands: &["wtf", "path", "test", "bench"],
    },
    CommandGroup {
        title: "Work with an AI agent",
        guides: &[Guide {
            label: "working with an AI agent",
            path: "16_working-with-an-ai-agent.md",
        }],
        commands: &["agent", "mcp", "lease", "proposal", "undo"],
    },
    CommandGroup {
        title: "Break things on purpose",
        guides: &[Guide {
            label: "chaos",
            path: "05_chaos.md",
        }],
        commands: &["fault", "gym"],
    },
    CommandGroup {
        title: "Security and access",
        guides: &[Guide {
            label: "security and access",
            path: "10_security.md",
        }],
        commands: &[
            "token", "secret", "ca", "identity", "sign", "audit", "policy",
        ],
    },
    CommandGroup {
        title: "Images and volumes",
        guides: &[Guide {
            label: "images and volumes",
            path: "11_images-and-volumes.md",
        }],
        commands: &["images", "build", "volumes", "snapshot"],
    },
    CommandGroup {
        title: "Upgrades and GitOps",
        guides: &[Guide {
            label: "operations",
            path: "12_operations.md",
        }],
        commands: &["upgrade", "verify", "gitops"],
    },
    CommandGroup {
        title: "Learn",
        guides: &[Guide {
            label: "under the hood",
            path: "06_under-the-hood.md",
        }],
        commands: &["manual", "source"],
    },
    CommandGroup {
        title: "Contributor tools",
        guides: &[Guide {
            label: "dev cluster",
            path: "../README.md#dev-cluster",
        }],
        commands: &["dev"],
    },
];

/// The published release the installer fetches, and how to label commands it
/// lacks. The manual is written on the development branch, so without labels
/// it would offer commands a fresh install rejects.
#[derive(Debug, Clone)]
pub struct Availability<'a> {
    /// What the installer's default release accepts.
    pub released: &'a ReleasedCli,
    /// Shown after each command that release lacks, e.g. `0.2.0, not in 0.1.6`.
    pub label: String,
}

/// Why the command reference couldn't be rendered or placed.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum CommandReferenceError {
    #[error(
        "relish command {0:?} is in no reference group; add it to GROUPS in src/relish/command_reference.rs"
    )]
    Ungrouped(String),
    #[error(
        "reference group {group:?} lists {command:?}, which relish does not have; remove it from GROUPS"
    )]
    UnknownCommand {
        group: &'static str,
        command: &'static str,
    },
    #[error("the document has no {START_MARKER} ... {END_MARKER} region")]
    MissingMarkers,
}

/// The lines of `command`'s `--help`, and every visible subcommand's, that
/// cite an issue, each prefixed with its command path.
///
/// Operators read `--help`, and an issue number tells them nothing (#3362).
/// Doc comments on clap types become the help, so an issue reference
/// belongs in a `//` comment beside them. Both binaries' tests call this.
pub fn issue_citations(command: &mut Command) -> Vec<String> {
    let mut found = Vec::new();
    let path = command.get_name().to_string();
    collect_issue_citations(command, &path, &mut found);
    found
}

fn collect_issue_citations(command: &mut Command, path: &str, found: &mut Vec<String>) {
    for line in command.render_long_help().to_string().lines() {
        if cites_an_issue(line) {
            found.push(format!("{path}: {}", line.trim()));
        }
    }
    for sub in command.get_subcommands_mut() {
        if sub.is_hide_set() {
            continue;
        }
        let path = format!("{path} {}", sub.get_name());
        collect_issue_citations(sub, &path, found);
    }
}

/// Whether `text` cites an issue the way our code does: a `#` and two or
/// more digits, no letter or digit after them, written as `(#657)`,
/// `, #366`, `#3284)` or, at the very start, `#2240:`, with no letter or
/// digit before the `#`. Those shapes leave out what else puts a `#`
/// before digits in our strings: another project's issue (`runc#5208`),
/// `PKCS#8`, a CSS
/// colour (`color: #444;`, `#0f0`), an HTML entity (`&#39;`) and "step
/// #2". The help-text tests and the source rule for user-visible strings
/// (#3362) both use it.
pub fn cites_an_issue(text: &str) -> bool {
    let chars: Vec<char> = text.chars().collect();
    chars.iter().enumerate().any(|(at, &c)| {
        if c != '#' {
            return false;
        }
        let digits = chars[at + 1..]
            .iter()
            .take_while(|c| c.is_ascii_digit())
            .count();
        let after = chars.get(at + 1 + digits).copied();
        if digits < 2 || after.is_some_and(char::is_alphanumeric) {
            return false;
        }
        let before = at.checked_sub(1).map(|index| chars[index]);
        // Another project's issue (`runc#5208`) or `PKCS#8`.
        if before.is_some_and(char::is_alphanumeric) {
            return false;
        }
        let after_comma = at >= 2 && chars[at - 1] == ' ' && chars[at - 2] == ',';
        before == Some('(') || after_comma || after == Some(')') || (at == 0 && after == Some(':'))
    })
}

/// Renders the command reference for `cli`, grouped by `groups`, one `###`
/// heading per group.
///
/// Hidden commands and clap's built-in `help` are left out. Every other
/// top-level command must appear in exactly one group. With `availability`,
/// each command the published release wouldn't accept carries its label.
pub fn render(
    cli: &Command,
    groups: &[CommandGroup],
    availability: Option<&Availability>,
) -> Result<String, CommandReferenceError> {
    let visible: Vec<&Command> = cli
        .get_subcommands()
        .filter(|command| is_documented(command))
        .collect();

    for command in &visible {
        let name = command.get_name();
        if !groups.iter().any(|group| group.commands.contains(&name)) {
            return Err(CommandReferenceError::Ungrouped(name.to_string()));
        }
    }

    let mut out = String::new();
    // An HTML comment: GitHub and `relish manual` both leave it out, so the
    // note reaches contributors editing the file and no one else.
    let _ = writeln!(
        out,
        "<!-- Generated from relish's own command definitions: \
         run `{REGENERATE_COMMAND}` after changing them. -->\n"
    );
    out.push_str(
        "Run `relish` with no command for the terminal UI. `relish help COMMAND` \
         (or `--help` anywhere) lists every flag; the sections above cover \
         [global flags](#relish-global-flags), \
         [environment variables](#environment-variables) and \
         [exit codes](#exit-codes).\n",
    );

    for group in groups {
        let links: Vec<String> = group
            .guides
            .iter()
            .map(|guide| format!("[{}]({})", guide.label, guide.path))
            .collect();
        // Writing to a String can't fail.
        let _ = write!(out, "\n### {}\n\n", group.title);
        if let Some((last, rest)) = links.split_last() {
            let list = if rest.is_empty() {
                last.clone()
            } else {
                format!("{} and {last}", rest.join(", "))
            };
            let _ = write!(out, "See {list}.\n\n");
        }
        for &name in group.commands {
            let command = visible
                .iter()
                .find(|command| command.get_name() == name)
                .ok_or(CommandReferenceError::UnknownCommand {
                    group: group.title,
                    command: name,
                })?;
            render_command(
                &mut out,
                command,
                &format!("relish {name}"),
                0,
                availability,
            );
        }
    }

    Ok(out)
}

/// Replaces the text between the markers in `document` with `section`.
pub fn replace_region(document: &str, section: &str) -> Result<String, CommandReferenceError> {
    let start = document
        .find(START_MARKER)
        .ok_or(CommandReferenceError::MissingMarkers)?;
    let body_start = start + START_MARKER.len();
    let end = document[body_start..]
        .find(END_MARKER)
        .ok_or(CommandReferenceError::MissingMarkers)?
        + body_start;
    Ok(format!(
        "{}\n{}{}",
        &document[..body_start],
        section,
        &document[end..]
    ))
}

fn is_documented(command: &Command) -> bool {
    !command.is_hide_set() && command.get_name() != "help"
}

fn render_command(
    out: &mut String,
    command: &Command,
    path: &str,
    depth: usize,
    availability: Option<&Availability>,
) {
    let indent = "  ".repeat(depth);
    let about = command
        .get_about()
        .map(|about| about.to_string())
        .unwrap_or_default();
    let synopsis = synopsis(command, path);
    let _ = write!(out, "{indent}- `{synopsis}`");
    if !about.is_empty() {
        let _ = write!(out, ": {about}");
    }
    if let Some(availability) = availability
        && availability.released.check(&synopsis).is_err()
    {
        let _ = write!(out, " *({})*", availability.label);
    }
    out.push('\n');
    for sub in command.get_subcommands().filter(|sub| is_documented(sub)) {
        render_command(
            out,
            sub,
            &format!("{path} {}", sub.get_name()),
            depth + 1,
            availability,
        );
    }
}

/// The command path followed by its required options and its positionals,
/// in the same shape clap's usage line uses.
fn synopsis(command: &Command, path: &str) -> String {
    let mut parts = vec![path.to_string()];
    for arg in command.get_arguments() {
        if arg.is_hide_set() || arg.is_positional() || !arg.is_required_set() {
            continue;
        }
        let flag = match (arg.get_long(), arg.get_short()) {
            (Some(long), _) => format!("--{long}"),
            (None, Some(short)) => format!("-{short}"),
            (None, None) => continue,
        };
        if arg.get_action().takes_values() {
            parts.push(format!("{flag} <{}>{}", value_name(arg), ellipsis(arg)));
        } else {
            parts.push(flag);
        }
    }
    for arg in command.get_positionals() {
        if arg.is_hide_set() {
            continue;
        }
        let choices: Vec<String> = arg
            .get_possible_values()
            .iter()
            .filter(|value| !value.is_hide_set())
            .map(|value| value.get_name().to_string())
            .collect();
        let name = if choices.is_empty() {
            value_name(arg)
        } else {
            choices.join("|")
        };
        if arg.is_required_set() {
            parts.push(format!("<{name}>{}", ellipsis(arg)));
        } else {
            parts.push(format!("[{name}]{}", ellipsis(arg)));
        }
    }
    parts.join(" ")
}

fn ellipsis(arg: &Arg) -> &'static str {
    let repeats = matches!(arg.get_action(), ArgAction::Append)
        || arg
            .get_num_args()
            .is_some_and(|range| range.max_values() > 1);
    if repeats { "..." } else { "" }
}

fn value_name(arg: &Arg) -> String {
    arg.get_value_names()
        .and_then(|names| names.first())
        .map(|name| name.to_string())
        .unwrap_or_else(|| arg.get_id().as_str().to_uppercase())
}

#[cfg(test)]
mod tests {
    #[test]
    fn help_lines_citing_an_issue_are_found_with_their_command() {
        let mut command = Command::new("relish").subcommand(
            Command::new("move")
                .about("Move an app")
                .arg(Arg::new("cold").long("cold").help("Starts there (#657).")),
        );
        let found = issue_citations(&mut command);
        assert_eq!(found, ["relish move: Starts there (#657)."]);
    }

    #[test]
    fn a_hash_after_a_letter_is_not_an_issue() {
        assert!(cites_an_issue("Bun refuses it, #366)."));
        assert!(cites_an_issue("#2240: takes no value"));
        assert!(!cites_an_issue("private key (PKCS#8 PEM)"));
        assert!(!cites_an_issue("no number #here"));
        assert!(cites_an_issue("(a rootless node has no such fence, #3284)"));
        assert!(cites_an_issue("waits (#3352)"));
        assert!(!cites_an_issue("issue #12 alone"));
        assert!(!cites_an_issue("color: #444; border: 1px solid #262626"));
        assert!(!cites_an_issue("&#39;"));
        assert!(!cites_an_issue("(1.3.0 to 1.3.5, runc#5208)"));
        assert!(!cites_an_issue("a colour (#0f0)"));
        assert!(!cites_an_issue("a colour #00ff00"));
        assert!(!cites_an_issue("step #2 of 3"));
        assert!(!cites_an_issue("ends with #"));
    }

    use super::*;

    const TEST_GROUPS: &[CommandGroup] = &[
        CommandGroup {
            title: "Apps",
            guides: &[Guide {
                label: "deploy an app",
                path: "01_deploy-an-app.md",
            }],
            commands: &["status", "exec"],
        },
        CommandGroup {
            title: "Chaos",
            guides: &[Guide {
                label: "chaos",
                path: "05_chaos.md",
            }],
            commands: &["fault"],
        },
    ];

    fn cli() -> Command {
        Command::new("relish")
            .subcommand(Command::new("status").about("Show cluster and app status."))
            .subcommand(
                Command::new("exec")
                    .about("Execute a command inside a running container.")
                    .arg(Arg::new("app").required(true))
                    .arg(Arg::new("command").action(ArgAction::Append))
                    .arg(Arg::new("namespace").long("namespace")),
            )
            .subcommand(
                Command::new("fault")
                    .about("Inject faults.")
                    .subcommand(
                        Command::new("kill")
                            .about("Kill instances.")
                            .arg(Arg::new("target").required(true))
                            .arg(
                                Arg::new("acknowledge")
                                    .long("acknowledge")
                                    .required(true)
                                    .action(ArgAction::SetTrue),
                            )
                            .arg(
                                Arg::new("node")
                                    .long("node")
                                    .required(true)
                                    .value_name("NODE_ID")
                                    .action(ArgAction::Append),
                            ),
                    )
                    .subcommand(
                        Command::new("mode")
                            .about("Pick a mode.")
                            .arg(Arg::new("mode").value_parser(["fast", "slow"])),
                    ),
            )
            .subcommand(Command::new("__internal").hide(true))
    }

    #[test]
    fn each_group_is_headed_and_links_to_its_manual_chapter() {
        let out = render(&cli(), TEST_GROUPS, None).unwrap();
        assert!(out.contains("\n### Apps\n\nSee [deploy an app](01_deploy-an-app.md).\n\n"));
        assert!(out.contains("\n### Chaos\n\nSee [chaos](05_chaos.md).\n\n"));
        assert!(out.find("### Apps").unwrap() < out.find("### Chaos").unwrap());
    }

    #[test]
    fn the_regenerate_command_is_only_in_a_comment_readers_dont_see() {
        let out = render(&cli(), TEST_GROUPS, None).unwrap();
        let comment_end = out.find("-->").unwrap();
        assert!(out.starts_with("<!-- "));
        assert!(out[..comment_end].contains(REGENERATE_COMMAND));
        assert!(!out[comment_end..].contains(REGENERATE_COMMAND));
        assert!(
            !out.contains("<details>"),
            "the manual's reader can't fold HTML"
        );
    }

    #[test]
    fn a_group_without_guides_links_nothing() {
        let groups = &[CommandGroup {
            title: "Everything",
            guides: &[],
            commands: &["status", "exec", "fault"],
        }];
        let out = render(&cli(), groups, None).unwrap();
        assert!(out.contains("\n### Everything\n\n- `relish status`"));
        assert!(!out.contains("See ."));
    }

    #[test]
    fn two_guides_read_as_a_sentence() {
        let groups = &[CommandGroup {
            title: "Apps",
            guides: &[
                Guide {
                    label: "deploy an app",
                    path: "01_deploy-an-app.md",
                },
                Guide {
                    label: "chaos",
                    path: "05_chaos.md",
                },
            ],
            commands: &["status", "exec", "fault"],
        }];
        let out = render(&cli(), groups, None).unwrap();
        assert!(
            out.contains("See [deploy an app](01_deploy-an-app.md) and [chaos](05_chaos.md).\n")
        );
    }

    #[test]
    fn commands_show_their_about_text_in_group_order() {
        let out = render(&cli(), TEST_GROUPS, None).unwrap();
        let status = out
            .find("- `relish status`: Show cluster and app status.")
            .unwrap();
        let exec = out.find("- `relish exec").unwrap();
        assert!(status < exec);
    }

    #[test]
    fn positionals_show_required_optional_and_repeated_shapes() {
        let out = render(&cli(), TEST_GROUPS, None).unwrap();
        assert!(out.contains(
            "- `relish exec <APP> [COMMAND]...`: Execute a command inside a running container."
        ));
    }

    #[test]
    fn subcommands_nest_under_their_parent_with_required_and_repeated_options() {
        let out = render(&cli(), TEST_GROUPS, None).unwrap();
        assert!(out.contains(
            "- `relish fault`: Inject faults.\n  - `relish fault kill --acknowledge --node <NODE_ID>... <TARGET>`: Kill instances.\n"
        ));
    }

    #[test]
    fn positional_choices_are_listed_inline() {
        let out = render(&cli(), TEST_GROUPS, None).unwrap();
        assert!(out.contains("- `relish fault mode [fast|slow]`: Pick a mode."));
    }

    #[test]
    fn hidden_commands_and_help_are_left_out() {
        let with_help = cli().subcommand(Command::new("help").about("Print help."));
        let out = render(&with_help, TEST_GROUPS, None).unwrap();
        assert!(!out.contains("__internal"));
        assert!(!out.contains("- `relish help"));
    }

    #[test]
    fn a_command_in_no_group_is_refused_by_name() {
        let extra = cli().subcommand(Command::new("wtf").about("Diagnose."));
        assert_eq!(
            render(&extra, TEST_GROUPS, None),
            Err(CommandReferenceError::Ungrouped("wtf".to_string()))
        );
    }

    #[test]
    fn a_group_naming_a_missing_command_is_refused() {
        let groups = &[CommandGroup {
            title: "Apps",
            guides: &[],
            commands: &["status", "exec", "fault", "gone"],
        }];
        assert_eq!(
            render(&cli(), groups, None),
            Err(CommandReferenceError::UnknownCommand {
                group: "Apps",
                command: "gone",
            })
        );
    }

    #[test]
    fn commands_the_published_release_lacks_carry_the_label() {
        let released = ReleasedCli::parse(
            "version\tv0.1.6\ncommand\trelish\ncommand\trelish status\ncommand\trelish fault\n",
        )
        .unwrap();
        let availability = Availability {
            released: &released,
            label: released.unreleased_label("0.2.0"),
        };
        let out = render(&cli(), TEST_GROUPS, Some(&availability)).unwrap();
        assert!(out.contains("- `relish status`: Show cluster and app status.\n"));
        assert!(out.contains(
            "- `relish exec <APP> [COMMAND]...`: Execute a command inside a running container. *(0.2.0, not in 0.1.6)*\n"
        ));
        assert!(out.contains("Kill instances. *(0.2.0, not in 0.1.6)*\n"));
    }

    #[test]
    fn replacing_the_region_keeps_everything_outside_the_markers() {
        let document = format!("intro\n{START_MARKER}\nold\n{END_MARKER}\noutro\n");
        let updated = replace_region(&document, "new\n").unwrap();
        assert_eq!(
            updated,
            format!("intro\n{START_MARKER}\nnew\n{END_MARKER}\noutro\n")
        );
        assert_eq!(replace_region(&updated, "new\n").unwrap(), updated);
    }

    #[test]
    fn a_document_without_markers_is_refused() {
        assert_eq!(
            replace_region("no markers here", "new\n"),
            Err(CommandReferenceError::MissingMarkers)
        );
        assert_eq!(
            replace_region(&format!("{START_MARKER} but no end"), "new\n"),
            Err(CommandReferenceError::MissingMarkers)
        );
    }
}
