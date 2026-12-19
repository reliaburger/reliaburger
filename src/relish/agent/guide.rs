//! `relish agent guide`, and every agent-facing file made from the same
//! chapter.
//!
//! The manual chapter "Working with an AI agent" is the one source. `relish
//! agent guide` prints it from the copy embedded in the binary, and
//! [`generate`] turns it into the files an agent finds elsewhere: `llms.txt`
//! and the `/agents` page on the website, the `reliaburger` skill, the Claude
//! Code plugin and its marketplace, the website's skills discovery index and
//! its copy of the skill, `relish mcp`'s MCP Registry entry (`server.json`)
//! and MCP Bundle manifest,
//! and the generated block of the repository's `AGENTS.md`. A test in `tests/suite/agent_docs.rs` compares
//! each file on disk with what [`generate`] makes, so none can drift, and
//! `make agent-docs` rewrites them.
//!
//! The chapter marks the parts the shorter files reuse with HTML comments,
//! such as `<!-- agent-brief:start -->` and `<!-- agent-brief:end -->`: see
//! [`Region`]. The command table between the `agent-commands` markers is
//! written from the clap definition of `relish agent`, so a new command shows
//! up in every file the next time someone runs `make agent-docs`, and the
//! drift test fails until they do.
//!
//! `relish agent guide` prints only the chapter's core: every section up to
//! and including the one that holds the `agent-sections` index, which
//! [`generate`] writes from the headings after it. Every other section comes
//! on demand, with `--section` (#2819), so an agent doesn't carry the whole
//! chapter in its context to read one part of it.

use std::fmt::Write as _;

use clap::Command;
use schemars::JsonSchema;
use serde::Serialize;
use serde_json::json;

use super::{AgentError, BuildInfo, CommandName, Envelope, ErrorCode, NextStep, budget};
use super::{Rendered, render};

/// The chapter's file name inside `docs/manual/`.
pub const CHAPTER_FILE: &str = "16_working-with-an-ai-agent.md";

/// The most the whole chapter may be, in bytes. `relish agent guide`
/// prints only its core, held to [`super::GUIDE_MAX_BYTES`], and the rest a
/// section at a time, so this cap is generous: it stops the chapter growing
/// without anyone noticing, not a paragraph at a time.
pub const CHAPTER_MAX_BYTES: usize = 128 * 1024;

/// The command that rewrites every generated file, quoted in each failure.
pub const REGENERATE_COMMAND: &str = "make agent-docs";

const REPOSITORY: &str = "https://github.com/reliaburger/reliaburger";
const SITE: &str = "https://reliaburger.com";
/// The worked-examples gallery's Markdown copy, on the site.
const GALLERY_MARKDOWN: &str = "examples/index.md";
const AUTHOR: &str = "Miko Pawlikowski";
const LICENSE: &str = "Apache-2.0";

/// The skill's name, which the Agent Skills format says must match its
/// directory.
pub const SKILL_NAME: &str = "reliaburger";

/// The longest skill description the Agent Skills format allows.
pub const SKILL_DESCRIPTION_MAX: usize = 1024;

/// When a client should load the skill. It leads the skill's description,
/// because a client decides from the description alone.
const SKILL_TRIGGER: &str = "Use when operating, debugging or upgrading a Reliaburger cluster, \
or when you suspect a bug in Reliaburger itself.";

/// Where to start and when to stop. It ends the skill's description, which
/// a model has in front of it on every turn; in the agent benchmark (#1679)
/// no model loaded the skill's body (#2828).
const SKILL_START: &str = "Start with `relish agent context` (the MCP tool `context`); for an \
app, `relish agent logs APP` and `relish agent spec APP` usually finish the job. Answer once \
you can name the app, the node and the cause.";

/// Paths of the generated files, relative to the repository root.
pub mod paths {
    /// The chapter itself: its command table is generated.
    pub const CHAPTER: &str = "docs/manual/16_working-with-an-ai-agent.md";
    /// The repository's instructions for coding agents.
    pub const AGENTS_MD: &str = "AGENTS.md";
    /// The [llms.txt](https://llmstxt.org/) index of the manual.
    pub const LLMS_TXT: &str = "docs/website/llms.txt";
    /// The website's `/agents.md`.
    pub const AGENTS_PAGE_MARKDOWN: &str = "docs/website/agents.md";
    /// The website's `/agents`.
    pub const AGENTS_PAGE_HTML: &str = "docs/website/agents.html";
    /// The Agent Skills file.
    pub const SKILL: &str = "plugins/reliaburger/skills/reliaburger/SKILL.md";
    /// The Claude Code plugin's manifest.
    pub const PLUGIN: &str = "plugins/reliaburger/.claude-plugin/plugin.json";
    /// The MCP server the Claude Code plugin starts: `relish mcp`.
    pub const PLUGIN_MCP: &str = "plugins/reliaburger/.mcp.json";
    /// The Claude Code marketplace this repository is.
    pub const MARKETPLACE: &str = ".claude-plugin/marketplace.json";
    /// The website's skills discovery index, in the format of Cloudflare's
    /// [Agent Skills Discovery RFC](https://github.com/cloudflare/agent-skills-discovery-rfc).
    pub const SKILL_INDEX: &str = "docs/website/.well-known/agent-skills/index.json";
    /// The website's copy of the skill, which the index points at.
    pub const SITE_SKILL: &str = "docs/website/.well-known/agent-skills/reliaburger/SKILL.md";
    /// `relish mcp`'s entry for the official
    /// [MCP Registry](https://registry.modelcontextprotocol.io).
    pub const MCP_SERVER: &str = "server.json";
    /// The `manifest.json` release packaging puts in each platform's MCP
    /// Bundle (`.mcpb`) beside that platform's `relish`.
    pub const MCPB_MANIFEST: &str = "scripts/release/mcpb-manifest.json";
}

/// The `$schema` of the skills discovery index: version 0.2.0 of the RFC.
pub const SKILL_INDEX_SCHEMA: &str = "https://schemas.agentskills.io/discovery/0.2.0/schema.json";

/// The `$schema` of `server.json`, the MCP Registry's format.
pub const MCP_SERVER_SCHEMA: &str =
    "https://static.modelcontextprotocol.io/schemas/2025-12-11/server.schema.json";

/// The [MCP Bundle](https://github.com/modelcontextprotocol/mcpb) manifest
/// format [`paths::MCPB_MANIFEST`] follows.
pub const MCPB_MANIFEST_VERSION: &str = "0.3";

/// Where a bundle keeps its `relish`, relative to the bundle's root.
pub const MCPB_ENTRY_POINT: &str = "server/relish";

/// The command that makes the read-only token a bundle's `token` setting
/// asks for. A day is enough for one session.
pub const READ_ONLY_TOKEN_COMMAND: &str =
    "relish token create --name agent --role read-only --ttl-days 1";

/// The bundle description's one line on credentials (#1695, decision (d)):
/// with the token setting empty, the bundle uses the current context, which
/// may hold an admin token.
pub const MCPB_ADMIN_ADVICE: &str = "With the token setting empty, relish uses its current \
context, which may hold an admin token, and warns on stderr when it does; make a read-only \
token with `relish token create --name agent --role read-only --ttl-days 1` and put it in \
the token setting.";

/// `relish mcp`'s name in the MCP Registry. The `io.github.reliaburger`
/// namespace is the one a GitHub login to the organisation proves.
pub const MCP_REGISTRY_NAME: &str = "io.github.reliaburger/relish";

/// The longest `description` the MCP Registry accepts.
pub const MCP_DESCRIPTION_MAX: usize = 100;

/// A marked part of the chapter (or of `AGENTS.md`) that a generated file
/// reuses or that [`generate`] rewrites.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Region {
    /// One paragraph saying what Reliaburger and `relish agent` are: the
    /// `llms.txt` blockquote, the skill's and the plugin's description.
    Summary,
    /// The rules an operating agent follows, short enough for a skill.
    Brief,
    /// The command table, written from the CLI definition.
    Commands,
    /// The index of the sections `relish agent guide` leaves out of its
    /// core, written from their headings. Its end marker closes the core.
    Sections,
    /// The repository's rules for agents that send a bug or a fix.
    Rules,
    /// The block of `AGENTS.md` this module writes.
    AgentsFile,
}

impl Region {
    fn name(self) -> &'static str {
        match self {
            Region::Summary => "summary",
            Region::Brief => "brief",
            Region::Commands => "commands",
            Region::Sections => "sections",
            Region::Rules => "rules",
            Region::AgentsFile => "generated",
        }
    }

    /// The comment that opens the region.
    pub fn start(self) -> String {
        format!("<!-- agent-{}:start -->", self.name())
    }

    /// The comment that closes the region.
    pub fn end(self) -> String {
        format!("<!-- agent-{}:end -->", self.name())
    }
}

/// Why the files couldn't be generated.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum GuideError {
    /// A region's markers are missing, repeated or out of order.
    #[error("{file} needs exactly one {start} followed by one {end}")]
    Markers {
        file: String,
        start: String,
        end: String,
    },
    /// The chapter's summary makes the skill's description too long.
    #[error("the skill description is {length} characters; the limit is {limit}", limit = SKILL_DESCRIPTION_MAX)]
    SkillDescriptionTooLong { length: usize },
}

/// Byte offsets of a region's body: just after its start marker's line and
/// at its end marker.
fn region_bounds(file: &str, text: &str, region: Region) -> Result<(usize, usize), GuideError> {
    let (start, end) = (region.start(), region.end());
    let error = || GuideError::Markers {
        file: file.to_string(),
        start: region.start(),
        end: region.end(),
    };
    if text.matches(&start).count() != 1 || text.matches(&end).count() != 1 {
        return Err(error());
    }
    let open = text.find(&start).ok_or_else(error)? + start.len();
    let close = text.find(&end).ok_or_else(error)?;
    if close < open {
        return Err(error());
    }
    Ok((open, close))
}

/// The text between a region's markers, without the blank lines around it.
pub fn region<'a>(file: &str, text: &'a str, region: Region) -> Result<&'a str, GuideError> {
    let (open, close) = region_bounds(file, text, region)?;
    Ok(text[open..close].trim_matches('\n'))
}

/// `text` with the body of `region` replaced by `body`.
pub fn replace_region(
    file: &str,
    text: &str,
    region: Region,
    body: &str,
) -> Result<String, GuideError> {
    let (open, close) = region_bounds(file, text, region)?;
    let body = body.trim_matches('\n');
    let mut out = String::with_capacity(text.len() + body.len());
    out.push_str(&text[..open]);
    out.push('\n');
    if !body.is_empty() {
        out.push_str(body);
        out.push('\n');
    }
    out.push_str(&text[close..]);
    Ok(out)
}

/// One `relish agent` command and what it does.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct CommandSummary {
    /// The command as typed, e.g. `relish agent source grep`.
    pub command: String,
    /// Its one-line help.
    pub about: String,
}

/// Every visible `relish agent` command that runs something, in the order
/// clap defines them: `source` itself is left out and its five commands are
/// listed.
pub fn commands(agent: &Command) -> Vec<CommandSummary> {
    let mut out = Vec::new();
    collect_commands(agent, "relish agent", &mut out);
    out
}

fn collect_commands(command: &Command, prefix: &str, out: &mut Vec<CommandSummary>) {
    for sub in command.get_subcommands() {
        if sub.is_hide_set() || sub.get_name() == "help" {
            continue;
        }
        let name = format!("{prefix} {}", sub.get_name());
        let has_children = sub
            .get_subcommands()
            .any(|child| !child.is_hide_set() && child.get_name() != "help");
        if has_children {
            collect_commands(sub, &name, out);
            continue;
        }
        let about = sub
            .get_about()
            .map(|about| about.to_string())
            .unwrap_or_default();
        out.push(CommandSummary {
            command: name,
            about: about.split_whitespace().collect::<Vec<_>>().join(" "),
        });
    }
}

/// The commands as a Markdown table.
pub fn command_table(commands: &[CommandSummary]) -> String {
    let mut table = String::from("| Command | What it does |\n|---|---|\n");
    for command in commands {
        let _ = writeln!(
            table,
            "| `{}` | {} |",
            command.command,
            command.about.replace('|', "\\|")
        );
    }
    table
}

/// The commands as the skill lists them: one row per `relish agent`
/// command, with a group's subcommands named in its row. An agent carries
/// the skill on every turn once it's loaded, so it says only enough to pick
/// a command; the chapter's table, which `relish agent guide` prints, has a
/// row for each subcommand.
pub fn skill_command_table(agent: &Command) -> String {
    let visible = |command: &Command| !command.is_hide_set() && command.get_name() != "help";
    let mut table = String::from("| Command | What it does |\n|---|---|\n");
    for sub in agent.get_subcommands().filter(|sub| visible(sub)) {
        let children: Vec<String> = sub
            .get_subcommands()
            .filter(|child| visible(child))
            .map(|child| format!("`{}`", child.get_name()))
            .collect();
        let command = match children.split_first() {
            None => format!("`relish agent {}`", sub.get_name()),
            Some((first, rest)) => {
                let first = first.trim_matches('`');
                let mut cell = format!("`relish agent {} {first}`", sub.get_name());
                for child in rest {
                    let _ = write!(cell, ", {child}");
                }
                cell
            }
        };
        let about = sub
            .get_about()
            .map(|about| one_line(&about.to_string()))
            .unwrap_or_default();
        let _ = writeln!(table, "| {command} | {} |", about.replace('|', "\\|"));
    }
    table
}

/// Whether `line` is one of the comments that steer generation or the doc
/// snippet checks, which no reader needs to see.
fn is_marker(line: &str) -> bool {
    let line = line.trim();
    line.starts_with("<!--")
        && line.ends_with("-->")
        && (line.contains("agent-") || line.contains("snippet:"))
}

/// `markdown` without its marker comments.
fn without_markers(markdown: &str) -> String {
    let mut out = String::with_capacity(markdown.len());
    let mut blank = false;
    for line in markdown.lines().filter(|line| !is_marker(line)) {
        // Dropping a marker can leave two blank lines; keep one.
        let is_blank = line.trim().is_empty();
        if is_blank && blank {
            continue;
        }
        blank = is_blank;
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// A region's text joined into one line, for a blockquote or a description.
fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// One `## ` section of the chapter.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct GuideSection {
    /// What `--section` takes: the heading's anchor, such as `through-mcp`.
    pub id: String,
    /// The heading, without `## `. The first section has the chapter's
    /// title.
    pub heading: String,
    /// Everything under the heading, as Markdown.
    pub markdown: String,
}

/// One line of the chapter's table of contents.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct ContentsEntry {
    /// What `--section` takes: the heading's anchor, such as `through-mcp`.
    pub id: String,
    /// The heading, without `## `.
    pub heading: String,
    /// The size of the section's Markdown, in bytes.
    pub bytes: usize,
}

/// How much of the chapter an answer holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum GuideScope {
    /// The chapter's core: how to read an answer, the safety rules, the
    /// commands, and an index of every other section.
    Core,
    /// The contents and the sections to read first: the core didn't fit
    /// the budget, and `next` says how to read the rest.
    Outline,
    /// The one section `--section` asked for.
    Section,
}

/// `data` for `relish agent guide`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct GuideData {
    /// The manual chapter this is, e.g. `16_working-with-an-ai-agent.md`.
    pub chapter: String,
    /// The chapter's title.
    pub title: String,
    /// Whether `sections` is the core, an outline's first sections, or the
    /// one section asked for.
    pub scope: GuideScope,
    /// An outline's table of contents: every section of the chapter, in
    /// order, with its id and size. Empty otherwise: the core ends with an
    /// index of the other sections, and a `section` answer follows one of
    /// them.
    pub contents: Vec<ContentsEntry>,
    /// The sections this answer holds, in order. Only a `truncated`
    /// section answer cuts one, at a paragraph break.
    pub sections: Vec<GuideSection>,
}

/// `relish agent guide`'s arguments.
#[derive(Debug, Clone, clap::Args)]
pub struct GuideArgs {
    /// One section instead of the core: its id (`reading-the-cluster`), its
    /// heading, or a command it explains (`report`).
    #[arg(long)]
    pub section: Option<String>,
}

/// The sections an outline holds, in order, when they fit: how to read an
/// answer, follow `next`, treat `untrusted` text as data and work
/// read-only, then the promises every command keeps.
pub const READ_FIRST: &[&str] = &["in-brief", "the-contract"];

/// The section an outline's `next` offers after [`READ_FIRST`]: every
/// field of the envelope.
pub const READ_NEXT: &str = "the-envelope";

/// The chapter split at its `## ` headings, outside code fences, with the
/// marker comments taken out.
pub fn sections(chapter: &str) -> (String, Vec<GuideSection>) {
    let cleaned = without_markers(chapter);
    let mut title = String::new();
    let mut sections: Vec<GuideSection> = Vec::new();
    let mut heading = String::new();
    let mut body = String::new();
    let mut in_fence = false;
    for line in cleaned.lines() {
        if line.trim_start().starts_with("```") {
            in_fence = !in_fence;
        }
        if !in_fence && title.is_empty() && line.starts_with("# ") {
            title = line[2..].trim().to_string();
            heading = title.clone();
            continue;
        }
        if !in_fence && let Some(next) = line.strip_prefix("## ") {
            let heading = std::mem::replace(&mut heading, next.trim().to_string());
            sections.push(GuideSection {
                id: slug(&heading),
                heading,
                markdown: std::mem::take(&mut body).trim().to_string(),
            });
            continue;
        }
        body.push_str(line);
        body.push('\n');
    }
    sections.push(GuideSection {
        id: slug(&heading),
        heading,
        markdown: body.trim().to_string(),
    });
    (title, sections)
}

/// `data` for `relish agent guide` from a chapter: every section, and the
/// contents an outline lists.
pub fn guide_data(chapter: &str) -> GuideData {
    let (title, sections) = sections(chapter);
    GuideData {
        chapter: CHAPTER_FILE.to_string(),
        title,
        scope: GuideScope::Core,
        contents: sections
            .iter()
            .map(|section| ContentsEntry {
                id: section.id.clone(),
                heading: section.heading.clone(),
                bytes: section.markdown.len(),
            })
            .collect(),
        sections,
    }
}

/// How many of the chapter's sections, from the first, are its core: those
/// that start before the end of the [`Region::Sections`] index, the index's
/// own section included. A chapter without the index is all core.
pub fn core_length(chapter: &str) -> usize {
    let end = Region::Sections.end();
    match chapter.find(&end) {
        Some(at) => sections(&chapter[..at]).1.len(),
        None => sections(chapter).1.len(),
    }
}

/// The envelope `relish agent guide` prints by default: the core of
/// `chapter`, whose last section indexes the rest.
pub fn guide_envelope(chapter: &str, relish: BuildInfo) -> Envelope<GuideData> {
    let mut data = guide_data(chapter);
    data.sections.truncate(core_length(chapter));
    data.contents = Vec::new();
    Envelope::answered(CommandName::Guide, relish, data).with_next(NextStep {
        run: "relish agent context".to_string(),
        why: "start here: the cluster's status and findings, each with the command that \
              answers it"
            .to_string(),
        read_only: true,
    })
}

/// The index of every section after the core, for the chapter's
/// [`Region::Sections`]: one line each, linking the section by its id, which
/// is what `--section` takes, and naming the commands it explains.
pub fn section_index(chapter: &str) -> String {
    let (_, all) = sections(chapter);
    let mut index = String::new();
    for section in all.iter().skip(core_length(chapter)) {
        let _ = write!(index, "- [{}](#{})", section.heading, section.id);
        let names: Vec<String> = COMMAND_SECTIONS
            .iter()
            .filter(|(_, id)| *id == section.id)
            .map(|(name, _)| format!("`{name}`"))
            .collect();
        if !names.is_empty() {
            let _ = write!(index, ": {}", names.join(", "));
        }
        index.push('\n');
    }
    index
}

/// The section that explains each `relish agent` command, so `--section`
/// takes a command's name too (#2796): agents asked for `--section report`
/// far more often than for `drafting-a-bug-report`. A test holds every
/// command to an entry and every entry to a section.
pub const COMMAND_SECTIONS: &[(&str, &str)] = &[
    ("guide", "commands"),
    ("version", "commands"),
    ("schema", "commands"),
    ("source", "reading-the-source"),
    ("logs", "reading-an-apps-logs"),
    ("spec", "reading-the-cluster"),
    ("manual", "searching-the-manual"),
    ("context", "reading-the-cluster"),
    ("diagnose", "reading-the-cluster"),
    ("explain", "reading-the-cluster"),
    ("timeline", "reading-the-cluster"),
    ("fault", "reading-the-cluster"),
    ("upgrade-check", "before-an-upgrade"),
    ("verify", "is-this-the-release"),
    ("report", "drafting-a-bug-report"),
    ("patch", "proving-a-fix"),
    ("setup", "wiring-up-your-agent"),
    ("lease", "taking-turns-leases"),
    ("propose", "proposing-a-change"),
    ("proposals", "proposing-a-change"),
    ("withdraw", "proposing-a-change"),
    ("undo", "proposing-a-change"),
    ("mcp", "through-mcp"),
];

/// Where in `sections` the one `wanted` names is: by id or heading, in any
/// case, with or without a leading `#`; else by a command's name, with or
/// without `relish agent` before it (`report`, `source grep`,
/// `upgrade_check`); else the one section whose id holds `wanted` as whole
/// words (`envelope`).
fn find_section(sections: &[GuideSection], wanted: &str) -> Option<usize> {
    let wanted = slug(wanted.trim().trim_start_matches('#'));
    let position = |id: &str| sections.iter().position(|section| section.id == id);
    if let Some(index) = position(&wanted) {
        return Some(index);
    }
    let command = wanted
        .trim_start_matches("relish-")
        .trim_start_matches("agent-")
        .replace('_', "-");
    let by_command = COMMAND_SECTIONS.iter().find(|(name, _)| {
        command == *name
            || command
                .strip_prefix(name)
                .is_some_and(|rest| rest.starts_with('-'))
    });
    if let Some((_, id)) = by_command {
        return position(id);
    }
    let words = format!("-{command}-");
    let mut holding = sections
        .iter()
        .enumerate()
        .filter(|(_, section)| format!("-{}-", section.id).contains(&words));
    match (holding.next(), holding.next()) {
        (Some((index, _)), None) => Some(index),
        _ => None,
    }
}

/// The section id closest to `wanted`, by edit distance over the ids and
/// the command names, for a "did you mean" (#2796).
fn closest_section(sections: &[GuideSection], wanted: &str) -> Option<String> {
    let wanted = slug(wanted.trim().trim_start_matches('#'));
    let ids = sections
        .iter()
        .map(|section| (section.id.as_str(), section.id.as_str()));
    // Each pair is rebuilt so its `'static` strings shorten to the
    // sections' lifetime: `chain` needs both sides' items to be one type.
    let commands = COMMAND_SECTIONS.iter().map(|&(name, id)| (name, id));
    ids.chain(commands)
        .min_by_key(|(name, _)| edit_distance(&wanted, name))
        .map(|(_, id)| id.to_string())
}

/// The Levenshtein distance between `a` and `b`: the fewest one-character
/// insertions, deletions and substitutions that turn one into the other.
fn edit_distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    // One row of the classic table at a time: `previous[j]` is the distance
    // between the first i-1 characters of `a` and the first j of `b`.
    let mut previous: Vec<usize> = (0..=b.len()).collect();
    for (i, a_char) in a.chars().enumerate() {
        let mut current = vec![i + 1; b.len() + 1];
        for (j, b_char) in b.iter().enumerate() {
            let substitution = previous[j] + usize::from(a_char != *b_char);
            current[j + 1] = substitution.min(previous[j + 1] + 1).min(current[j] + 1);
        }
        previous = current;
    }
    previous[b.len()]
}

/// A `next` step that reads the section `id`.
fn read_section(id: &str, why: String) -> NextStep {
    NextStep {
        run: format!("relish agent guide --section {id}"),
        why,
        read_only: true,
    }
}

/// The envelope for `relish agent guide --section wanted`, or why there's
/// no such section.
///
/// A section bigger than `max_bytes` is cut at the last paragraph break
/// that fits, outside code blocks, never inside a sentence: the answer is
/// marked `truncated`, a warning says how much it kept, and the first
/// `next` step asks for the whole section.
fn section_envelope(
    data: GuideData,
    wanted: &str,
    relish: BuildInfo,
    max_bytes: usize,
) -> Result<Envelope<GuideData>, AgentError> {
    let Some(index) = find_section(&data.sections, wanted) else {
        let ids: Vec<&str> = data
            .contents
            .iter()
            .map(|entry| entry.id.as_str())
            .collect();
        let guess = closest_section(&data.sections, wanted)
            .map(|id| format!("did you mean {id:?}? "))
            .unwrap_or_default();
        return Err(AgentError::new(
            ErrorCode::NotFound,
            format!("the guide has no section {wanted:?}"),
        )
        .with_hint(format!(
            "{guess}--section takes a section id, a heading or a relish agent command; \
             sections: {}",
            ids.join(", ")
        )));
    };
    let following = data.contents.get(index + 1).cloned();
    let section = data.sections[index].clone();
    // The contents came with the outline; a section answer leaves them out
    // so the section has the budget to itself.
    let make = |markdown: &str, overflow: Option<budget::Overflow>| {
        let one = GuideData {
            chapter: data.chapter.clone(),
            title: data.title.clone(),
            scope: GuideScope::Section,
            contents: Vec::new(),
            sections: vec![GuideSection {
                markdown: markdown.to_string(),
                ..section.clone()
            }],
        };
        let mut envelope = Envelope::answered(CommandName::Guide, relish.clone(), one);
        if let Some(overflow) = overflow {
            envelope = envelope.mark_truncated().with_warning(format!(
                "guide_section_cut: {} is {} bytes and this is its first {}, up to a \
                 paragraph break",
                section.id,
                section.markdown.len(),
                markdown.len()
            ));
            // Under `relish mcp`'s ceiling the whole section may be out of
            // reach, and then no step asks for it (#1829).
            if let Some(rerun) = overflow.rerun_budget() {
                envelope = envelope.with_next(NextStep {
                    run: budget::rerun_with(
                        &format!("relish agent guide --section {}", section.id),
                        rerun,
                    ),
                    why: overflow
                        .out_of_reach()
                        .unwrap_or_else(|| format!("the whole section, {} bytes", overflow.whole)),
                    read_only: true,
                });
            }
        }
        if let Some(entry) = &following {
            envelope = envelope.with_next(read_section(
                &entry.id,
                format!(
                    "the next section, {:?}, {} bytes",
                    entry.heading, entry.bytes
                ),
            ));
        }
        envelope
    };
    let whole = make(&section.markdown, None);
    let size = rendered_length(&whole);
    if size <= max_bytes {
        return Ok(whole);
    }
    let overflow = budget::Overflow {
        whole: size,
        max_bytes,
    };
    let cut = paragraph_breaks(&section.markdown)
        .into_iter()
        .rev()
        .map(|end| make(&section.markdown[..end], Some(overflow)))
        .find(|envelope| rendered_length(envelope) <= max_bytes);
    Ok(cut.unwrap_or_else(|| make("", Some(overflow))))
}

/// The byte offsets of the blank lines in `markdown` outside code blocks:
/// the places a section can be cut between paragraphs.
fn paragraph_breaks(markdown: &str) -> Vec<usize> {
    let mut breaks = Vec::new();
    let mut offset: usize = 0;
    let mut in_fence = false;
    for line in markdown.split_inclusive('\n') {
        if line.trim_start().starts_with("```") {
            in_fence = !in_fence;
        }
        if !in_fence && line.trim().is_empty() {
            // Cut before the blank line, so the kept part ends with text.
            breaks.push(offset.saturating_sub(1));
        }
        offset += line.len();
    }
    breaks
}

/// One line of JSON's length, newline included, as [`render`] counts it.
fn rendered_length<T: Serialize>(envelope: &Envelope<T>) -> usize {
    serde_json::to_vec(envelope).map_or(usize::MAX, |json| json.len() + 1)
}

/// The outline of the chapter, for a budget too small for its core: the
/// contents, as many of [`READ_FIRST`] as fit whole, and `next` steps to
/// the ones that didn't and to [`READ_NEXT`]. `whole` is the core answer's
/// size in bytes.
fn outline_envelope(
    data: GuideData,
    relish: BuildInfo,
    whole: usize,
    max_bytes: usize,
) -> Envelope<GuideData> {
    // Under `relish mcp`'s ceiling the core may be out of reach, and then
    // the warning doesn't offer it (#1829).
    let all_of_it = match (budget::Overflow { whole, max_bytes }).rerun_budget() {
        Some(rerun) => format!(
            ", or the whole core with `{}`",
            budget::rerun_with("relish agent guide", rerun)
        ),
        None => String::new(),
    };
    let warning = format!(
        "guide_outline: the guide's core is {whole} bytes, more than this budget of \
         {max_bytes}, so this is its contents and the sections to read first, each whole; \
         read another with --section ID{all_of_it}"
    );
    let build = |sections: Vec<GuideSection>| {
        let mut steps = Vec::new();
        for id in READ_FIRST {
            let kept = sections.iter().any(|section| section.id == *id);
            if let (false, Some(entry)) = (kept, data.contents.iter().find(|e| e.id == *id)) {
                steps.push(read_section(
                    id,
                    format!(
                        "read this first, {} bytes; it didn't fit this budget",
                        entry.bytes
                    ),
                ));
            }
        }
        steps.push(read_section(
            READ_NEXT,
            "how to read every answer, field by field; --section takes any id in data.contents"
                .to_string(),
        ));
        let outline = GuideData {
            scope: GuideScope::Outline,
            sections,
            ..data.clone()
        };
        let envelope = Envelope::answered(CommandName::Guide, relish.clone(), outline)
            .with_warning(warning.clone());
        steps.into_iter().fold(envelope, Envelope::with_next)
    };
    let mut kept: Vec<GuideSection> = Vec::new();
    for id in READ_FIRST {
        let Some(section) = data.sections.iter().find(|section| section.id == *id) else {
            continue;
        };
        let mut tried = kept.clone();
        tried.push(section.clone());
        if rendered_length(&build(tried.clone())) <= max_bytes {
            kept = tried;
        }
    }
    build(kept)
}

/// The answer to `relish agent guide` over `chapter`: the one section
/// `section` names; else the chapter's core when it fits `max_bytes`; else
/// its outline, which holds only whole sections.
pub fn answer(
    chapter: &str,
    relish: BuildInfo,
    section: Option<&str>,
    max_bytes: usize,
    rerun: &str,
) -> Rendered {
    let max_bytes = max_bytes.max(super::MIN_MAX_BYTES);
    if let Some(wanted) = section {
        let data = guide_data(chapter);
        return match section_envelope(data, wanted, relish.clone(), max_bytes) {
            Ok(envelope) => render(&envelope, max_bytes, rerun),
            Err(error) => render(
                &Envelope::<()>::failed(CommandName::Guide, relish, error),
                max_bytes,
                rerun,
            ),
        };
    }
    let core = guide_envelope(chapter, relish.clone());
    let size = rendered_length(&core);
    if size <= max_bytes {
        return render(&core, max_bytes, rerun);
    }
    let outline = outline_envelope(guide_data(chapter), relish, size, max_bytes);
    render(&outline, max_bytes, rerun)
}

/// Run `relish agent guide` against the chapter embedded in this binary.
pub fn run(max_bytes: usize, section: Option<&str>, rerun: &str) -> Rendered {
    let Some(asset) = crate::relish::manual::assets::ManualAssets::get(CHAPTER_FILE) else {
        let error = AgentError::new(
            ErrorCode::Internal,
            format!("this relish was built without the manual chapter {CHAPTER_FILE}"),
        );
        return super::failure(CommandName::Guide, error, max_bytes, rerun);
    };
    let chapter = String::from_utf8_lossy(asset.data.as_ref());
    answer(&chapter, BuildInfo::current(), section, max_bytes, rerun)
}

// ---------------------------------------------------------------------------
// The generated files
// ---------------------------------------------------------------------------

/// A manual chapter, as `llms.txt` lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManualEntry {
    /// File name inside `docs/manual/`.
    pub file: String,
    /// The chapter's `# ` title.
    pub title: String,
}

/// What [`generate`] reads.
#[derive(Debug, Clone, Copy)]
pub struct Inputs<'a> {
    /// The chapter as it is on disk.
    pub chapter: &'a str,
    /// `AGENTS.md` as it is on disk; only its generated block changes.
    pub agents_md: &'a str,
    /// Every manual chapter, in order.
    pub manual: &'a [ManualEntry],
    /// The Cargo package version, which pins `llms.txt`'s links to the
    /// release tag and versions the plugin.
    pub version: &'a str,
    /// Every website page's Markdown copy, for `llms.txt`.
    pub site: &'a [SitePage],
}

/// A website page's Markdown copy, as `llms.txt` lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SitePage {
    /// The copy's path on the site, e.g. `compare/nomad.md`.
    pub markdown: String,
    /// The page's `<title>`.
    pub title: String,
}

/// One generated file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Artefact {
    /// Path relative to the repository root.
    pub path: &'static str,
    /// What the file should hold.
    pub contents: String,
}

/// The first line of every generated Markdown file that can carry one.
fn generated_note() -> String {
    format!(
        "<!-- Generated from {} by `{REGENERATE_COMMAND}`: edit the chapter, not this file. -->",
        paths::CHAPTER
    )
}

/// Every generated file, from the chapter and the CLI definition.
///
/// The chapter comes first, with its command table rewritten, and every
/// other file is made from that fresh copy.
pub fn generate(inputs: &Inputs<'_>, agent: &Command) -> Result<Vec<Artefact>, GuideError> {
    let table = command_table(&commands(agent));
    let chapter = replace_region(paths::CHAPTER, inputs.chapter, Region::Commands, &table)?;
    let chapter = replace_region(
        paths::CHAPTER,
        &chapter,
        Region::Sections,
        &section_index(&chapter),
    )?;
    let summary = one_line(region(paths::CHAPTER, &chapter, Region::Summary)?);
    let brief = region(paths::CHAPTER, &chapter, Region::Brief)?.to_string();
    let rules = region(paths::CHAPTER, &chapter, Region::Rules)?.to_string();
    let (title, _) = sections(&chapter);
    let page = manual_links_absolute(&without_markers(&chapter), inputs.version);
    let skill = skill_md(&summary, &brief, &skill_command_table(agent))?;

    let agents_md = replace_region(
        paths::AGENTS_MD,
        inputs.agents_md,
        Region::AgentsFile,
        &agents_md_block(&rules, &brief),
    )?;

    Ok(vec![
        Artefact {
            path: paths::CHAPTER,
            contents: chapter.clone(),
        },
        Artefact {
            path: paths::AGENTS_MD,
            contents: agents_md,
        },
        Artefact {
            path: paths::LLMS_TXT,
            contents: llms_txt(&summary, &brief, &title, inputs),
        },
        Artefact {
            path: paths::AGENTS_PAGE_MARKDOWN,
            contents: format!("{}\n\n{page}", generated_note()),
        },
        Artefact {
            path: paths::AGENTS_PAGE_HTML,
            contents: agents_html(&title, &summary, &page, inputs.version),
        },
        Artefact {
            path: paths::SKILL_INDEX,
            contents: skill_index_json(&skill_description(&summary)?, &skill),
        },
        Artefact {
            path: paths::SITE_SKILL,
            contents: skill.clone(),
        },
        Artefact {
            path: paths::SKILL,
            contents: skill,
        },
        Artefact {
            path: paths::PLUGIN,
            contents: plugin_json(&summary, inputs.version),
        },
        Artefact {
            path: paths::PLUGIN_MCP,
            contents: plugin_mcp_json(),
        },
        Artefact {
            path: paths::MARKETPLACE,
            contents: marketplace_json(&summary),
        },
        Artefact {
            path: paths::MCP_SERVER,
            contents: mcp_server_json(agent, inputs.version),
        },
        Artefact {
            path: paths::MCPB_MANIFEST,
            contents: mcpb_manifest_json(agent, inputs.version),
        },
    ])
}

/// `markdown` with every link to another manual chapter (`12_operations.md`,
/// relative to `docs/manual/`) pointed at that chapter in the release tag.
/// `/agents` and `/agents.md` live on the website, where a relative chapter
/// link would land on nothing.
fn manual_links_absolute(markdown: &str, version: &str) -> String {
    let base = format!("{REPOSITORY}/blob/v{version}/docs/manual/");
    let mut out = String::with_capacity(markdown.len());
    let mut rest = markdown;
    while let Some(at) = rest.find("](") {
        let (head, tail) = rest.split_at(at + 2);
        out.push_str(head);
        if tail.starts_with(|c: char| c.is_ascii_digit()) {
            out.push_str(&base);
        }
        rest = tail;
    }
    out.push_str(rest);
    out
}

/// The paths among `artefacts` whose file on disk differs, or is missing.
/// `on_disk` reads a repository-relative path.
pub fn stale_paths(
    artefacts: &[Artefact],
    on_disk: impl Fn(&str) -> Option<String>,
) -> Vec<&'static str> {
    artefacts
        .iter()
        .filter(|artefact| on_disk(artefact.path).as_deref() != Some(artefact.contents.as_str()))
        .map(|artefact| artefact.path)
        .collect()
}

fn agents_md_block(rules: &str, brief: &str) -> String {
    format!(
        "{note}\n\n{rules}\n\n## Debugging a running cluster\n\n\
         If you're operating or debugging a Reliaburger cluster rather than editing \
         this code, the manual's [Working with an AI agent]({chapter}) chapter is for \
         you, and `relish agent guide` prints it.\n\n{brief}",
        note = generated_note(),
        chapter = paths::CHAPTER,
    )
}

fn llms_txt(summary: &str, brief: &str, title: &str, inputs: &Inputs<'_>) -> String {
    let version = inputs.version;
    let raw = format!("https://raw.githubusercontent.com/reliaburger/reliaburger/v{version}");
    let tree = format!("{REPOSITORY}/tree/v{version}");
    let mut out = format!("# Reliaburger\n\n> {summary}\n\n{brief}\n\n## Start here\n\n");
    let _ = writeln!(
        out,
        "- [{title}]({raw}/{chapter}): the agent chapter; `relish agent guide` prints \
         the copy that matches your installed `relish`",
        chapter = paths::CHAPTER,
    );
    // The gallery (#2559): an agent recommends what it has seen work.
    if inputs
        .site
        .iter()
        .any(|page| page.markdown == GALLERY_MARKDOWN)
    {
        let _ = writeln!(
            out,
            "- [Worked examples]({SITE}/{GALLERY_MARKDOWN}): complete, tested configs for \
             common shapes (a web app with Postgres, a worker with a queue, a cron job, a \
             static site, an app from Kubernetes YAML, a batch array), each with its \
             commands and output"
        );
    }
    out.push_str("\n## Manual\n\n");
    for entry in inputs
        .manual
        .iter()
        .filter(|entry| entry.file != CHAPTER_FILE)
    {
        let _ = writeln!(out, "- [{}]({raw}/docs/manual/{})", entry.title, entry.file);
    }
    if !inputs.site.is_empty() {
        out.push_str("\n## Website\n\nEvery page on reliaburger.com, as Markdown.\n\n");
        for page in inputs.site {
            let _ = writeln!(out, "- [{}]({SITE}/{})", page.title, page.markdown);
        }
    }
    out.push_str("\n## Optional\n\n");
    let _ = writeln!(
        out,
        "- [Building Reliaburger]({tree}/docs/book): the book, how and why each part was built"
    );
    let _ = writeln!(
        out,
        "- [Design documents]({tree}/docs/design): one per subsystem"
    );
    let _ = writeln!(
        out,
        "- [Whitepaper]({raw}/docs/whitepaper.md): the architecture in one document"
    );
    // The appliance is our own Linux distribution, netbooted by `relish
    // netboot`; the manual says how to use it, these say how it works.
    let _ = writeln!(
        out,
        "- [Becoming the Operating System]({raw}/docs/book/15a-becoming-the-os.md): how \
         the appliance OS, `relish netboot`, claiming and A/B OS updates were built, \
         and what real hardware taught us"
    );
    let _ = writeln!(
        out,
        "- [The appliance's design]({raw}/docs/design/appliance.md): the image, \
         `relish netboot`, claiming, seeds and `relish os`"
    );
    let _ = writeln!(
        out,
        "- [The appliance's recipe]({tree}/image): the mkosi configuration, the \
         netboot installer, iPXE scripts and the lab tools"
    );
    out
}

/// `text` with `&`, `<`, `>` and `"` escaped for HTML.
fn escape_html(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// `text` percent-encoded for a URL query value: everything but the
/// unreserved characters of RFC 3986 becomes `%XX`.
fn percent_encode(text: &str) -> String {
    let mut out = String::with_capacity(text.len() * 3);
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
            out.push(char::from(byte));
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

/// One-click links that add `relish mcp` to an agent client, each made from
/// the same name and command line `relish agent setup` writes. Each client
/// shows the server and asks before it adds anything.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallLinks {
    /// Cursor's `cursor://` deeplink.
    pub cursor: String,
    /// The same, through cursor.com, for pages that strip custom schemes.
    pub cursor_web: String,
    /// VS Code's `vscode:mcp/install` link.
    pub vscode: String,
    /// The same, through vscode.dev, for pages that strip custom schemes.
    pub vscode_web: String,
    /// Goose's `goose://extension` link.
    pub goose: String,
    /// The Claude Code command that adds the same server.
    pub claude_code: String,
}

/// The install links for `relish mcp`.
pub fn install_links() -> InstallLinks {
    use base64::Engine as _;
    let name = super::setup::MCP_SERVER_NAME;
    let mut words = super::setup::MCP_COMMAND_LINE.iter().copied();
    let command = words.next().unwrap_or("relish");
    let args: Vec<&str> = words.collect();

    let cursor_config = base64::engine::general_purpose::STANDARD
        .encode(json!({"command": command, "args": args}).to_string());
    let cursor_query = format!("name={name}&config={}", percent_encode(&cursor_config));
    let vscode = format!(
        "vscode:mcp/install?{}",
        percent_encode(&json!({"name": name, "command": command, "args": args}).to_string())
    );
    let mut goose = format!("goose://extension?cmd={}", percent_encode(command));
    for arg in &args {
        let _ = write!(goose, "&arg={}", percent_encode(arg));
    }
    let _ = write!(
        goose,
        "&id={name}&name={}&description={}",
        percent_encode("Reliaburger"),
        percent_encode(super::setup::MCP_DESCRIPTION)
    );
    InstallLinks {
        cursor: format!("cursor://anysphere.cursor-deeplink/mcp/install?{cursor_query}"),
        cursor_web: format!("https://cursor.com/en/install-mcp?{cursor_query}"),
        vscode_web: format!(
            "https://insiders.vscode.dev/redirect?url={}",
            percent_encode(&vscode)
        ),
        vscode,
        goose,
        claude_code: format!(
            "claude mcp add {name} -- {}",
            super::setup::MCP_COMMAND_LINE.join(" ")
        ),
    }
}

/// A heading's anchor, the way GitHub makes one: lower case, spaces to `-`,
/// punctuation other than `-` and `_` dropped.
fn slug(heading: &str) -> String {
    heading
        .trim()
        .chars()
        .filter_map(|c| match c {
            ' ' => Some('-'),
            c if c.is_alphanumeric() || c == '-' || c == '_' => Some(c.to_ascii_lowercase()),
            _ => None,
        })
        .collect()
}

fn markdown_to_html(markdown: &str) -> String {
    use pulldown_cmark::{Options, Parser, html};
    let mut out = String::new();
    html::push_html(&mut out, Parser::new_ext(markdown, Options::ENABLE_TABLES));
    out
}

/// The box near the top of `/agents` with the install buttons, the Claude
/// Code line and what they need.
fn install_box(version: &str) -> String {
    let links = install_links();
    format!(
        r##"<aside class="agents-install" id="add-to-your-agent" aria-labelledby="add-to-your-agent-title">
<h2 id="add-to-your-agent-title">Add it to your agent <a class="permalink" href="#add-to-your-agent" aria-label="Link to the install buttons">#</a></h2>
<p>Each button adds one MCP server, <code>{name}</code>, that runs <code>{line}</code>: read-only tools over stdio, with no port, no trust flag and no auto-approval. Your client shows the entry and asks before it adds it. Install <code>relish</code> {version} or later first (<code>relish agent version</code> says which you have); the server runs the <code>relish</code> on your <code>PATH</code>.</p>
<p class="agents-install-buttons"><a class="install-button" href="{cursor}">Add to Cursor</a><a class="install-button" href="{vscode}">Add to VS Code</a><a class="install-button" href="{goose}">Add to Goose</a></p>
<p>Claude Code, from a shell:</p>
<pre><code data-install-command>{claude}</code></pre>
<p>Or let <code>relish agent setup</code> find every agent on this machine and show the change before it writes anything (see <a href="#wiring-up-your-agent">Wiring up your agent</a>). Give the server a read-only token: see <a href="#a-read-only-token">A read-only token</a>.</p>
</aside>
"##,
        name = escape_html(super::setup::MCP_SERVER_NAME),
        line = escape_html(&super::setup::MCP_COMMAND_LINE.join(" ")),
        version = escape_html(version),
        cursor = escape_html(&links.cursor),
        vscode = escape_html(&links.vscode),
        goose = escape_html(&links.goose),
        claude = escape_html(&links.claude_code),
    )
}

/// The page's body: the intro, the install box, a list of the sections, and
/// each `## ` section as a `<section>` whose `id` is its heading's slug, so
/// `/agents#how-reliaburger-is-tested` links to one and CSS can style it.
fn agents_body(page: &str, version: &str) -> String {
    let (title, sections) = sections(page);
    let mut sections = sections.into_iter();
    let mut body = format!("<h1>{}</h1>\n", escape_html(&title));
    if let Some(intro) = sections.next() {
        body.push_str(&markdown_to_html(&intro.markdown));
    }
    body.push_str(&install_box(version));
    let sections: Vec<GuideSection> = sections.collect();
    body.push_str("<nav class=\"agents-contents\" aria-label=\"On this page\">\n<h2>On this page</h2>\n<ol>\n");
    for section in &sections {
        let _ = writeln!(
            body,
            "<li><a href=\"#{}\">{}</a></li>",
            slug(&section.heading.replace('`', "")),
            inline_html(&section.heading)
        );
    }
    body.push_str("</ol>\n</nav>\n");
    for section in &sections {
        let id = slug(&section.heading.replace('`', ""));
        let _ = write!(
            body,
            "<section class=\"agents-section\" id=\"{id}\">\n<h2>{heading} <a class=\"permalink\" href=\"#{id}\" aria-label=\"Link to this section\">#</a></h2>\n{content}</section>\n",
            heading = inline_html(&section.heading),
            content = markdown_to_html(&section.markdown),
        );
    }
    body
}

/// A heading's Markdown as inline HTML, without the paragraph around it.
fn inline_html(markdown: &str) -> String {
    let html = markdown_to_html(markdown);
    html.trim()
        .trim_start_matches("<p>")
        .trim_end_matches("</p>")
        .to_string()
}

fn agents_html(title: &str, summary: &str, page: &str, version: &str) -> String {
    let body = agents_body(page, version);
    format!(
        r##"<!doctype html>
<!-- Generated from {chapter} by `{REGENERATE_COMMAND}`: edit the chapter, not this file. -->
<html lang="en">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1">
  <meta name="description" content="{description}">
  <meta name="theme-color" content="#181b19">
  <title>{title} · Reliaburger</title>
  <link rel="stylesheet" href="style.css">
  <link rel="alternate" type="text/markdown" href="agents.md">
</head>
<body>
  <a class="skip" href="#main">Skip to content</a>
  <div class="page">
    <header class="masthead">
      <a class="wordmark" href="./" aria-label="Reliaburger home"><span class="mark" aria-hidden="true">r/</span>reliaburger</a>
      <nav aria-label="Main navigation"><a href="./#install">Install</a><a href="./agents.md">Markdown</a><a href="./llms.txt">llms.txt</a><a href="{REPOSITORY}">GitHub ↗</a></nav>
    </header>
    <main id="main" class="agents-page">
{body}    </main>
    <footer><span>Reliaburger · by {AUTHOR}</span><a href="./agents.md">This page as Markdown</a><span class="footer-note">Generated from the manual chapter {title_escaped}. Static HTML and CSS; the site’s copy script adds the copy buttons. No tracking or third-party requests.</span></footer>
  </div>
  <script src="assets/copy.js" defer></script>
</body>
</html>
"##,
        chapter = paths::CHAPTER,
        description = escape_html(summary),
        title = escape_html(title),
        title_escaped = escape_html(&format!("“{title}”")),
    )
}

fn skill_description(summary: &str) -> Result<String, GuideError> {
    let description = format!("{SKILL_TRIGGER} {summary} {SKILL_START}");
    let length = description.chars().count();
    if length > SKILL_DESCRIPTION_MAX {
        return Err(GuideError::SkillDescriptionTooLong { length });
    }
    Ok(description)
}

fn skill_md(summary: &str, brief: &str, table: &str) -> Result<String, GuideError> {
    // A JSON string is a valid YAML double-quoted scalar, which survives the
    // colons and backticks in the summary.
    let description = serde_json::Value::String(skill_description(summary)?).to_string();
    Ok(format!(
        "---\nname: {SKILL_NAME}\ndescription: {description}\nlicense: {LICENSE}\n---\n\n\
         {note}\n\n# Reliaburger\n\n{brief}\n\n## Commands\n\n{table}\n\
         `relish agent guide --section COMMAND` explains one, and `relish agent schema \
         COMMAND` gives the shape of its answer.\n",
        note = generated_note(),
    ))
}

fn pretty_json(value: &serde_json::Value) -> String {
    // Serialising a `Value` built from `json!` can't fail.
    let mut text = serde_json::to_string_pretty(value).unwrap_or_default();
    text.push('\n');
    text
}

fn plugin_json(summary: &str, version: &str) -> String {
    pretty_json(&json!({
        "name": SKILL_NAME,
        "version": version,
        "description": summary,
        "author": {"name": AUTHOR},
        "homepage": format!("{SITE}/agents"),
        "repository": REPOSITORY,
        "license": LICENSE,
        "keywords": ["reliaburger", "relish", "orchestrator", "containers", "sre"],
    }))
}

/// The plugin's `.mcp.json`: the same server, under the same name, that
/// `relish agent setup` writes into an agent's own config, with each
/// command's own default budget (`--max-bytes 0`): 24 KiB, so the guide's
/// core comes whole in one call. The plugin is Claude
/// Code's, with a window for those; `relish mcp`'s own 8 KiB is for small
/// local models, and setup's clients include Goose, which runs them
/// (#1687).
fn plugin_mcp_json() -> String {
    let mut words = super::setup::MCP_COMMAND_LINE.iter();
    let command = words.next().copied().unwrap_or("relish");
    let mut args: Vec<&str> = words.copied().collect();
    args.extend(["--max-bytes", "0"]);
    let mut servers = serde_json::Map::new();
    servers.insert(
        super::setup::MCP_SERVER_NAME.to_string(),
        json!({"command": command, "args": args}),
    );
    pretty_json(&json!({ "mcpServers": servers }))
}

fn marketplace_json(summary: &str) -> String {
    pretty_json(&json!({
        "name": "reliaburger",
        "description": "Reliaburger's own Claude Code plugin, from its repository.",
        "owner": {"name": AUTHOR, "url": REPOSITORY},
        "plugins": [{
            "name": SKILL_NAME,
            "source": "./plugins/reliaburger",
            "description": summary,
        }],
    }))
}

/// The SHA-256 of `bytes`, as the skills index writes a digest.
fn sha256_digest(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    format!("sha256:{}", hex::encode(Sha256::digest(bytes)))
}

/// `/.well-known/agent-skills/index.json`: one `skill-md` entry, the
/// website's copy of the skill, with the digest of its exact bytes. A client
/// checks the digest before it installs the skill, so the index changes
/// whenever the skill does.
fn skill_index_json(description: &str, skill: &str) -> String {
    pretty_json(&json!({
        "$schema": SKILL_INDEX_SCHEMA,
        "skills": [{
            "name": SKILL_NAME,
            "type": "skill-md",
            "description": description,
            "url": format!("/.well-known/agent-skills/{SKILL_NAME}/SKILL.md"),
            "digest": sha256_digest(skill.as_bytes()),
        }],
    }))
}

/// What the registry entry says `relish mcp` is, within
/// [`MCP_DESCRIPTION_MAX`] characters.
pub const MCP_DESCRIPTION: &str =
    "Read-only Reliaburger cluster diagnosis: the relish agent commands as MCP tools.";

/// The tools `relish mcp` serves by default, with their descriptions.
fn served_tools(agent: &Command) -> Vec<(String, String)> {
    use crate::relish::mcp::tools;
    tools::derive(agent.clone(), &tools::data_schema)
        .into_iter()
        .map(|spec| {
            let description = spec
                .tool
                .description
                .as_deref()
                .unwrap_or_default()
                .to_string();
            (spec.tool.name.to_string(), description)
        })
        .collect()
}

/// `server.json` for the MCP Registry.
///
/// The committed file has no `packages` entry: a package's `fileSha256` is
/// the digest of a release's `.mcpb` bundle, which only exists once the
/// release is built. Promotion writes the entry it publishes, with one
/// `mcpb` package per platform (`scripts/release/mcp_registry.py`). Until
/// then the entry says what the server is, how to start it and which tools
/// it has, in the publisher-provided `_meta` the schema leaves open, and
/// gives the install line.
fn mcp_server_json(agent: &Command, version: &str) -> String {
    let tools: Vec<String> = served_tools(agent)
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    pretty_json(&json!({
        "$schema": MCP_SERVER_SCHEMA,
        "name": MCP_REGISTRY_NAME,
        "title": "Reliaburger relish",
        "description": MCP_DESCRIPTION,
        "version": version,
        "websiteUrl": format!("{SITE}/agents"),
        "repository": {"url": REPOSITORY, "source": "github"},
        "_meta": {
            "io.modelcontextprotocol.registry/publisher-provided": {
                "install": format!("curl -fsSL {SITE}/install.sh | sh -s -- --install-only"),
                "command": super::setup::MCP_COMMAND_LINE,
                "transport": "stdio",
                "readOnly": true,
                "tools": tools,
                "documentation": format!(
                    "{REPOSITORY}/blob/v{version}/{chapter}",
                    chapter = paths::CHAPTER
                ),
            },
        },
    }))
}

/// The [MCP Bundle](https://github.com/modelcontextprotocol/mcpb)
/// `manifest.json` for `relish mcp`.
///
/// Release packaging (`scripts/release/package.py`) zips it with one
/// platform's `relish` at [`MCPB_ENTRY_POINT`], sets `version` to the
/// release's and narrows `compatibility.platforms` to that platform. A
/// client that installs the bundle runs the `relish` inside it, so the
/// command is relative to the bundle's directory, never a `relish` on the
/// `PATH`.
///
/// It asks for nothing by default. Two optional settings, an endpoint and a
/// read-only token, reach `relish` as `RELIABURGER_ENDPOINT` and
/// `RELIABURGER_TOKEN`. A client passes a setting the user left blank as
/// an empty string, and `relish` treats an empty variable as unset, so an
/// unconfigured bundle uses `relish`'s current context (#1695).
fn mcpb_manifest_json(agent: &Command, version: &str) -> String {
    let tools: Vec<serde_json::Value> = served_tools(agent)
        .into_iter()
        .map(|(name, description)| json!({"name": name, "description": description}))
        .collect();
    let args: Vec<&str> = super::setup::MCP_COMMAND_LINE
        .iter()
        .skip(1)
        .copied()
        .collect();
    pretty_json(&json!({
        "manifest_version": MCPB_MANIFEST_VERSION,
        "name": "relish",
        "display_name": "Reliaburger relish",
        "version": version,
        "description": MCP_DESCRIPTION,
        "long_description": format!("{MCP_DESCRIPTION}\n\n{MCPB_ADMIN_ADVICE}"),
        "author": {"name": AUTHOR, "url": SITE},
        "repository": {"type": "git", "url": REPOSITORY},
        "homepage": format!("{SITE}/agents"),
        "documentation": format!(
            "{REPOSITORY}/blob/v{version}/{chapter}",
            chapter = paths::CHAPTER
        ),
        "support": format!("{REPOSITORY}/issues"),
        "license": LICENSE,
        "keywords": ["reliaburger", "relish", "orchestrator", "containers", "sre"],
        "server": {
            "type": "binary",
            "entry_point": MCPB_ENTRY_POINT,
            "mcp_config": {
                "command": format!("${{__dirname}}/{MCPB_ENTRY_POINT}"),
                "args": args,
                "env": {
                    "RELIABURGER_ENDPOINT": "${user_config.endpoint}",
                    "RELIABURGER_TOKEN": "${user_config.token}",
                },
            },
        },
        "user_config": {
            "endpoint": {
                "type": "string",
                "title": "Cluster API endpoint (optional)",
                "description": "The Bun API address, such as https://10.0.0.5:9117. \
                    Leave it empty to use relish's current context.",
                "required": false,
                "default": "",
            },
            "token": {
                "type": "string",
                "title": "Read-only API token (optional)",
                "description": format!(
                    "A read-only token, made with `{READ_ONLY_TOKEN_COMMAND}`: \
                     {REPOSITORY}/blob/main/docs/manual/{CHAPTER_FILE}#a-read-only-token. \
                     Leave it empty to use relish's current context."
                ),
                "sensitive": true,
                "required": false,
                "default": "",
            },
        },
        "tools": tools,
        "compatibility": {"platforms": ["darwin", "linux"]},
    }))
}

#[cfg(test)]
mod tests {
    use super::super::agent_command;
    use super::*;

    const FIXTURE_CHAPTER: &str = "# Working with an AI agent\n\n\
<!-- agent-summary:start -->\nReliaburger is an orchestrator.\nIts CLI is `relish`.\n<!-- agent-summary:end -->\n\n\
Intro paragraph.\n\n## In brief\n\n\
<!-- agent-brief:start -->\n- **Run `relish agent guide` first.**\n<!-- agent-brief:end -->\n\n\
## Commands\n\n<!-- agent-commands:start -->\nstale table\n<!-- agent-commands:end -->\n\n\
```sh\n## not a heading inside a fence\nrelish agent guide\n```\n\n\
## More sections\n\n<!-- agent-sections:start -->\nstale index\n<!-- agent-sections:end -->\n\n\
## Sending us a fix\n\n<!-- agent-rules:start -->\n- **Disclose.**\n<!-- agent-rules:end -->\n";

    const FIXTURE_AGENTS_MD: &str = "# Agents working on Reliaburger\n\nHand-written intro.\n\n\
<!-- agent-generated:start -->\nold\n<!-- agent-generated:end -->\n";

    fn fixture_manual() -> Vec<ManualEntry> {
        vec![
            ManualEntry {
                file: "00_getting-started.md".to_string(),
                title: "Getting started".to_string(),
            },
            ManualEntry {
                file: CHAPTER_FILE.to_string(),
                title: "Working with an AI agent".to_string(),
            },
        ]
    }

    fn fixture_site() -> Vec<SitePage> {
        vec![
            SitePage {
                markdown: "index.md".to_string(),
                title: "Reliaburger".to_string(),
            },
            SitePage {
                markdown: "compare/nomad.md".to_string(),
                title: "Reliaburger compared with Nomad".to_string(),
            },
            SitePage {
                markdown: "examples/index.md".to_string(),
                title: "Worked examples · Reliaburger".to_string(),
            },
        ]
    }

    /// A stand-in for `relish agent`, so the snapshots don't move every time
    /// a real command lands.
    fn fixture_agent() -> Command {
        Command::new("agent")
            .subcommand(Command::new("guide").about("This chapter, as Markdown sections."))
            .subcommand(Command::new("hidden").hide(true))
            .subcommand(
                Command::new("source")
                    .about("The source.")
                    .subcommand(Command::new("grep").about("Search it | quickly.")),
            )
    }

    fn generated() -> Vec<Artefact> {
        let manual = fixture_manual();
        let inputs = Inputs {
            chapter: FIXTURE_CHAPTER,
            agents_md: FIXTURE_AGENTS_MD,
            manual: &manual,
            version: "0.2.7",
            site: &fixture_site(),
        };
        generate(&inputs, &fixture_agent()).unwrap()
    }

    fn artefact(path: &str) -> String {
        generated()
            .into_iter()
            .find(|artefact| artefact.path == path)
            .unwrap()
            .contents
    }

    #[test]
    fn links_to_other_manual_chapters_leave_the_website_for_the_release_tag() {
        let markdown = "See [operations](12_operations.md#is-this-the-release), \
                        [below](#in-brief) and [the site](https://reliaburger.com/).";
        assert_eq!(
            manual_links_absolute(markdown, "0.2.7"),
            "See [operations](https://github.com/reliaburger/reliaburger/blob/v0.2.7/docs/manual/\
             12_operations.md#is-this-the-release), [below](#in-brief) and \
             [the site](https://reliaburger.com/)."
        );
    }

    #[test]
    fn the_agents_page_links_no_manual_chapter_by_a_relative_path() {
        let chapter = FIXTURE_CHAPTER.replace(
            "Intro paragraph.",
            "Intro paragraph, see [operations](12_operations.md).",
        );
        let manual = fixture_manual();
        let inputs = Inputs {
            chapter: &chapter,
            agents_md: FIXTURE_AGENTS_MD,
            manual: &manual,
            version: "0.2.7",
            site: &fixture_site(),
        };
        let generated = generate(&inputs, &fixture_agent()).unwrap();
        for path in [paths::AGENTS_PAGE_HTML, paths::AGENTS_PAGE_MARKDOWN] {
            let page = &generated
                .iter()
                .find(|artefact| artefact.path == path)
                .unwrap()
                .contents;
            assert!(
                page.contains("blob/v0.2.7/docs/manual/12_operations.md"),
                "{path}: {page}"
            );
            assert!(!page.contains("(12_operations.md") && !page.contains("\"12_operations.md"));
        }
    }

    #[test]
    fn commands_come_from_the_cli_definition_leaves_only_without_hidden_ones() {
        let names: Vec<String> = commands(&fixture_agent())
            .into_iter()
            .map(|command| command.command)
            .collect();
        assert_eq!(names, ["relish agent guide", "relish agent source grep"]);
    }

    #[test]
    fn the_real_cli_lists_guide_and_every_source_command() {
        let names: Vec<String> = commands(&agent_command())
            .into_iter()
            .map(|command| command.command)
            .collect();
        for expected in [
            "relish agent guide",
            "relish agent version",
            "relish agent schema",
            "relish agent source version",
            "relish agent source grep",
            "relish agent source extract",
        ] {
            assert!(names.iter().any(|name| name == expected), "{names:?}");
        }
        assert!(!names.iter().any(|name| name == "relish agent source"));
    }

    #[test]
    fn a_missing_or_repeated_marker_is_an_error() {
        assert!(region("x.md", "no markers", Region::Brief).is_err());
        let twice =
            "<!-- agent-brief:start -->\n<!-- agent-brief:start -->\n<!-- agent-brief:end -->";
        assert!(region("x.md", twice, Region::Brief).is_err());
        let backwards = "<!-- agent-brief:end -->\n<!-- agent-brief:start -->";
        assert!(region("x.md", backwards, Region::Brief).is_err());
    }

    #[test]
    fn replacing_a_region_keeps_everything_around_it() {
        let text = "before\n<!-- agent-brief:start -->\nold\n<!-- agent-brief:end -->\nafter\n";
        let replaced = replace_region("x.md", text, Region::Brief, "new\n").unwrap();
        assert_eq!(
            replaced,
            "before\n<!-- agent-brief:start -->\nnew\n<!-- agent-brief:end -->\nafter\n"
        );
        assert_eq!(
            replace_region("x.md", &replaced, Region::Brief, "new").unwrap(),
            replaced,
            "replacing is idempotent"
        );
    }

    #[test]
    fn generation_is_deterministic_and_idempotent() {
        let first = generated();
        assert_eq!(first, generated());
        let chapter = &first[0].contents;
        let agents = &first[1].contents;
        let manual = fixture_manual();
        let again = generate(
            &Inputs {
                chapter,
                agents_md: agents,
                manual: &manual,
                version: "0.2.7",
                site: &fixture_site(),
            },
            &fixture_agent(),
        )
        .unwrap();
        assert_eq!(first, again, "regenerating from the output changes nothing");
    }

    #[test]
    fn every_artefact_carries_the_brief_or_the_whole_chapter() {
        let brief = "Run `relish agent guide` first.";
        for artefact in generated() {
            if [paths::PLUGIN_MCP, paths::MCP_SERVER, paths::MCPB_MANIFEST].contains(&artefact.path)
            {
                // Server entries, with no room for prose; their own tests
                // check them.
                continue;
            }
            if artefact.path.ends_with(".json") {
                assert!(
                    artefact
                        .contents
                        .contains("Reliaburger is an orchestrator. Its CLI is `relish`."),
                    "{} lacks the summary",
                    artefact.path
                );
            } else if artefact.path.ends_with(".html") {
                assert!(
                    artefact
                        .contents
                        .contains("Run <code>relish agent guide</code> first."),
                    "{} lacks the brief",
                    artefact.path
                );
            } else {
                assert!(
                    artefact.contents.contains(brief),
                    "{} lacks the brief",
                    artefact.path
                );
            }
        }
    }

    #[test]
    fn llms_txt_lists_every_manual_chapter_pinned_to_the_release_tag() {
        let llms = artefact(paths::LLMS_TXT);
        assert!(llms.starts_with("# Reliaburger\n\n> Reliaburger is an orchestrator."));
        assert!(llms.contains(
            "https://raw.githubusercontent.com/reliaburger/reliaburger/v0.2.7/docs/manual/00_getting-started.md"
        ));
        assert_eq!(
            llms.matches(CHAPTER_FILE).count(),
            1,
            "the agent chapter is under Start here only"
        );
    }

    /// The appliance is a distribution of our own, so an agent asked about
    /// netbooting needs more than the manual: how it was built, its design,
    /// and where its recipe lives.
    #[test]
    fn llms_txt_points_at_the_appliance_os_and_how_it_was_built() {
        let llms = artefact(paths::LLMS_TXT);
        let optional = llms
            .split("\n## Optional\n")
            .nth(1)
            .expect("an Optional section");
        for link in [
            "(https://raw.githubusercontent.com/reliaburger/reliaburger/v0.2.7/docs/book/15a-becoming-the-os.md)",
            "(https://raw.githubusercontent.com/reliaburger/reliaburger/v0.2.7/docs/design/appliance.md)",
            "(https://github.com/reliaburger/reliaburger/tree/v0.2.7/image)",
        ] {
            assert!(optional.contains(link), "no {link} in:\n{optional}");
        }
    }

    #[test]
    fn a_chapter_changed_without_regenerating_is_stale() {
        let fresh = generated();
        let on_disk = |path: &str| {
            fresh
                .iter()
                .find(|artefact| artefact.path == path)
                .map(|artefact| artefact.contents.clone())
        };
        assert!(stale_paths(&fresh, on_disk).is_empty());

        let manual = fixture_manual();
        let edited = FIXTURE_CHAPTER.replace("first.**", "first, always.**");
        let changed = generate(
            &Inputs {
                chapter: &edited,
                agents_md: FIXTURE_AGENTS_MD,
                manual: &manual,
                version: "0.2.7",
                site: &fixture_site(),
            },
            &fixture_agent(),
        )
        .unwrap();
        let stale = stale_paths(&changed, on_disk);
        for path in [
            paths::CHAPTER,
            paths::AGENTS_MD,
            paths::LLMS_TXT,
            paths::AGENTS_PAGE_MARKDOWN,
            paths::AGENTS_PAGE_HTML,
            paths::SKILL,
        ] {
            assert!(stale.contains(&path), "{path} isn't stale: {stale:?}");
        }
    }

    #[test]
    fn a_skill_description_over_the_limit_is_refused() {
        let long = "word ".repeat(250);
        assert!(matches!(
            skill_description(&long),
            Err(GuideError::SkillDescriptionTooLong { .. })
        ));
    }

    #[test]
    fn sections_split_at_headings_outside_fences_without_markers() {
        let (title, sections) = sections(FIXTURE_CHAPTER);
        assert_eq!(title, "Working with an AI agent");
        let headings: Vec<&str> = sections.iter().map(|s| s.heading.as_str()).collect();
        assert_eq!(
            headings,
            [
                "Working with an AI agent",
                "In brief",
                "Commands",
                "More sections",
                "Sending us a fix"
            ]
        );
        assert!(sections[2].markdown.contains("## not a heading"));
        assert!(sections.iter().all(|s| !s.markdown.contains("<!--")));
    }

    #[test]
    fn the_embedded_chapter_has_every_region() {
        let asset = crate::relish::manual::assets::ManualAssets::get(CHAPTER_FILE).unwrap();
        let chapter = String::from_utf8_lossy(asset.data.as_ref()).into_owned();
        for marked in [
            Region::Summary,
            Region::Brief,
            Region::Commands,
            Region::Sections,
            Region::Rules,
        ] {
            assert!(region(CHAPTER_FILE, &chapter, marked).is_ok(), "{marked:?}");
        }
    }

    /// The headings `relish agent guide` answers with at `max_bytes`, and
    /// the whole answer.
    fn guide_headings(max_bytes: usize) -> (Vec<String>, serde_json::Value) {
        let rendered = run(max_bytes, None, "relish agent guide");
        assert_eq!(rendered.exit, super::super::ExitStatus::Answered);
        let value: serde_json::Value = serde_json::from_str(&rendered.json).unwrap();
        assert_eq!(value["command"], "guide");
        assert_eq!(value["data"]["title"], "Working with an AI agent");
        let headings = value["data"]["sections"]
            .as_array()
            .unwrap()
            .iter()
            .map(|section| section["heading"].as_str().unwrap().to_string())
            .collect();
        (headings, value)
    }

    /// The chapter as this binary embeds it.
    fn embedded_chapter() -> String {
        let asset = crate::relish::manual::assets::ManualAssets::get(CHAPTER_FILE).unwrap();
        String::from_utf8_lossy(asset.data.as_ref()).into_owned()
    }

    /// By default `relish agent guide` answers with the chapter's core
    /// (#2819): the brief, how to read an answer, the safety rules and the
    /// commands, ending with the index of every other section. It cuts
    /// nothing and asks for no bigger budget.
    #[test]
    fn guide_answers_with_the_core_ending_with_the_section_index() {
        let (headings, value) = guide_headings(super::super::DEFAULT_MAX_BYTES);
        assert_eq!(value["data"]["scope"], "core");
        assert_eq!(value["truncated"], false, "{headings:?}");
        assert_eq!(value["data"]["contents"], serde_json::json!([]));
        let all = embedded_sections();
        let core = core_length(&embedded_chapter());
        let expected: Vec<&str> = all[..core].iter().map(|s| s.heading.as_str()).collect();
        assert_eq!(headings, expected);
        for heading in ["In brief", "A read-only token", "The envelope", "Commands"] {
            assert!(headings.iter().any(|h| h == heading), "{heading}");
        }
        assert_eq!(headings.last().map(String::as_str), Some("More sections"));
        let index = value["data"]["sections"][core - 1]["markdown"]
            .as_str()
            .unwrap();
        assert!(
            index.contains("](#setting-up-a-cluster-for-your-human)"),
            "{index}"
        );
        for next in value["next"].as_array().unwrap() {
            let run = next["run"].as_str().unwrap();
            assert!(!run.contains("--max-bytes"), "asks for more: {run}");
        }
        assert_eq!(value["next"][0]["run"], "relish agent context");
    }

    /// The core rides along in an agent's context for the whole session,
    /// so it's held to `GUIDE_MAX_BYTES`, 20 KiB (#2819). The whole chapter
    /// was 81,873 bytes when it hit its old 80 KiB budget; the detail now
    /// lives in sections an agent fetches when it needs them. Outgrowing
    /// this means moving a section out of the core, not raising it.
    #[test]
    fn the_guides_core_fits_its_budget() {
        let rendered = run(1024 * 1024, None, "relish agent guide");
        let core = rendered.json.len();
        assert!(
            core <= super::super::GUIDE_MAX_BYTES,
            "relish agent guide's core is {core} bytes, over {}: move a section of \
             {CHAPTER_FILE} after the agent-sections index",
            super::super::GUIDE_MAX_BYTES
        );
    }

    /// The whole chapter has a cap too, a generous one: every section must
    /// still fit an agent's budget whole, and people read it in `relish
    /// manual`.
    #[test]
    fn the_whole_chapter_stays_under_its_cap() {
        let whole = embedded_chapter().len();
        assert!(
            whole <= CHAPTER_MAX_BYTES,
            "{CHAPTER_FILE} is {whole} bytes, over {CHAPTER_MAX_BYTES}"
        );
    }

    /// The index at the end of the core names every section after it, once
    /// each and in order, by the id `--section` takes, and no section in
    /// the core.
    #[test]
    fn the_section_index_lists_every_section_after_the_core() {
        let chapter = embedded_chapter();
        let all = embedded_sections();
        let core = core_length(&chapter);
        assert!(core > 1 && core < all.len(), "{core} of {}", all.len());
        let index = region(CHAPTER_FILE, &chapter, Region::Sections).unwrap();
        let linked: Vec<&str> = index
            .lines()
            .map(|line| {
                let start = line.find("](#").unwrap() + 3;
                let end = start + line[start..].find(')').unwrap();
                &line[start..end]
            })
            .collect();
        let after: Vec<&str> = all[core..].iter().map(|s| s.id.as_str()).collect();
        assert_eq!(linked, after);
        assert_eq!(index, section_index(&chapter).trim_end());
    }

    /// Every section, in the core or not, answers `--section` by its id,
    /// whole at the default budget.
    #[test]
    fn every_section_is_reachable_by_its_id() {
        for section in embedded_sections() {
            let value = guide_at(super::super::DEFAULT_MAX_BYTES, Some(&section.id));
            assert_eq!(value["ok"], true, "{}: {value}", section.id);
            assert_eq!(value["data"]["scope"], "section");
            assert_eq!(value["truncated"], false, "{}", section.id);
            assert_eq!(
                value["data"]["sections"][0]["markdown"],
                section.markdown.as_str()
            );
        }
    }

    /// Every error code the envelope can carry is named in the core, so an
    /// agent reading a failure never has to fetch a section to learn what
    /// its code means.
    #[test]
    fn the_guides_core_lists_every_error_code() {
        let schema = serde_json::to_value(schemars::schema_for!(ErrorCode)).unwrap();
        let codes: Vec<&str> = schema["enum"]
            .as_array()
            .or_else(|| schema["oneOf"].as_array())
            .unwrap()
            .iter()
            .flat_map(|item| {
                item.as_str()
                    .into_iter()
                    .chain(
                        item["enum"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(|v| v.as_str()),
                    )
                    .chain(item["const"].as_str())
            })
            .collect();
        assert!(codes.len() >= 18, "{schema}");
        let (_, value) = guide_headings(super::super::DEFAULT_MAX_BYTES);
        let core = value["data"]["sections"].to_string();
        for code in codes {
            assert!(
                core.contains(&format!("`{code}`")),
                "the core doesn't name {code}"
            );
        }
    }

    /// `relish manual` still shows the whole chapter to people, every
    /// section, the ones after the core included.
    #[test]
    fn the_manual_shows_the_whole_chapter() {
        let chapter = crate::relish::manual::assets::chapters()
            .into_iter()
            .find(|chapter| chapter.file == CHAPTER_FILE)
            .unwrap();
        let lines = crate::relish::manual::render::markdown_to_lines(&chapter.markdown);
        let text: Vec<String> = lines.iter().map(|line| line.to_string()).collect();
        let text = text.join("\n");
        for section in embedded_sections().iter().skip(1) {
            assert!(
                text.contains(&section.heading),
                "{} is missing",
                section.heading
            );
        }
        assert!(!text.contains("agent-sections"), "markers stay hidden");
    }

    /// The guide answered at `max_bytes`, for `section` if given, as JSON.
    fn guide_at(max_bytes: usize, section: Option<&str>) -> serde_json::Value {
        let rendered = run(max_bytes, section, "relish agent guide");
        serde_json::from_str(&rendered.json).unwrap()
    }

    /// Every section's Markdown in the embedded chapter, by id.
    fn embedded_sections() -> Vec<GuideSection> {
        sections(&embedded_chapter()).1
    }

    /// A budget smaller than the chapter used to drop sections from the
    /// end, which at MCP's 8 KiB left a small model the introduction and
    /// half the brief. Now it answers with the contents, each section with
    /// its size, and the sections to read first, each whole, and `next`
    /// names the section after them (#1687).
    #[test]
    fn a_budget_smaller_than_the_chapter_answers_with_its_outline() {
        let core = guide_at(1024 * 1024, None);
        assert_eq!(core["data"]["scope"], "core");
        assert_eq!(core["data"]["contents"], serde_json::json!([]));
        let all = embedded_sections();
        for budget in [8 * 1024, 12 * 1024] {
            let value = guide_at(budget, None);
            assert_eq!(value["ok"], true);
            assert_eq!(value["data"]["scope"], "outline", "{budget}");
            assert_eq!(value["truncated"], false, "nothing is cut: {budget}");
            let kept: Vec<&str> = value["data"]["sections"]
                .as_array()
                .unwrap()
                .iter()
                .map(|section| section["id"].as_str().unwrap())
                .collect();
            assert_eq!(kept, READ_FIRST, "{budget}");
            for section in value["data"]["sections"].as_array().unwrap() {
                let id = section["id"].as_str().unwrap();
                let original = all.iter().find(|s| s.id == id).unwrap();
                assert_eq!(
                    section["markdown"],
                    original.markdown.as_str(),
                    "whole: {id}"
                );
            }
            assert_eq!(
                value["next"][0]["run"],
                format!("relish agent guide --section {READ_NEXT}")
            );
            let warning = value["warnings"][0].as_str().unwrap();
            assert!(warning.starts_with("guide_outline: "), "{warning}");
            assert!(value.to_string().len() < budget);
        }
    }

    /// The table of contents lists every section once, in order, with the
    /// size of its Markdown.
    #[test]
    fn the_contents_list_every_section_with_its_size() {
        let value = guide_at(8 * 1024, None);
        let contents = value["data"]["contents"].as_array().unwrap();
        let all = embedded_sections();
        assert_eq!(contents.len(), all.len());
        for (entry, section) in contents.iter().zip(&all) {
            assert_eq!(entry["id"], section.id.as_str());
            assert_eq!(entry["heading"], section.heading.as_str());
            assert_eq!(entry["bytes"], section.markdown.len());
        }
        let ids: Vec<&str> = all.iter().map(|section| section.id.as_str()).collect();
        for id in READ_FIRST.iter().chain([&READ_NEXT]) {
            assert!(ids.contains(id), "{id} isn't a section: {ids:?}");
        }
        let unique: std::collections::BTreeSet<&str> = ids.iter().copied().collect();
        assert_eq!(unique.len(), ids.len(), "section ids repeat: {ids:?}");
    }

    /// When a budget is too small for a section to read first, the outline
    /// leaves it out whole, keeps any later one that fits, and its `next`
    /// asks for the one left out, by name, rather than cutting it.
    #[test]
    fn a_section_to_read_first_that_doesnt_fit_is_named_in_next() {
        let value = guide_at(4 * 1024, None);
        assert_eq!(value["data"]["scope"], "outline");
        assert_eq!(value["truncated"], false);
        let kept: Vec<&str> = value["data"]["sections"]
            .as_array()
            .unwrap()
            .iter()
            .map(|section| section["id"].as_str().unwrap())
            .collect();
        assert_eq!(kept, ["the-contract"]);
        let runs: Vec<&str> = value["next"]
            .as_array()
            .unwrap()
            .iter()
            .map(|step| step["run"].as_str().unwrap())
            .collect();
        assert_eq!(
            runs,
            [
                "relish agent guide --section in-brief",
                "relish agent guide --section the-envelope",
            ]
        );
    }

    /// `--section` takes an id or a heading, in any case, answers with that
    /// one section whole, and offers the next one.
    #[test]
    fn a_section_is_found_by_id_or_heading_and_offers_the_next() {
        for wanted in ["through-mcp", "Through MCP", "#through-mcp"] {
            let value = guide_at(8 * 1024, Some(wanted));
            assert_eq!(value["ok"], true, "{wanted}");
            assert_eq!(value["data"]["scope"], "section");
            let sections = value["data"]["sections"].as_array().unwrap();
            assert_eq!(sections.len(), 1);
            assert_eq!(sections[0]["heading"], "Through MCP");
            assert_eq!(
                value["next"][0]["run"],
                "relish agent guide --section wiring-up-your-agent"
            );
        }
    }

    /// The last section has no next one to offer.
    #[test]
    fn the_last_section_offers_no_next_section() {
        let last = embedded_sections().pop().unwrap();
        let value = guide_at(8 * 1024, Some(&last.id));
        assert_eq!(value["data"]["sections"][0]["id"], last.id.as_str());
        assert_eq!(value["next"], serde_json::json!([]));
    }

    /// An unknown section is `not_found`, and the hint lists every id.
    #[test]
    fn an_unknown_section_is_not_found_and_lists_the_ids() {
        let rendered = run(8 * 1024, Some("no-such-section"), "relish agent guide");
        assert_ne!(rendered.exit, super::super::ExitStatus::Answered);
        let value: serde_json::Value = serde_json::from_str(&rendered.json).unwrap();
        assert_eq!(value["error"]["code"], "not_found");
        let hint = value["error"]["hint"].as_str().unwrap();
        assert!(
            hint.contains("in-brief") && hint.contains("through-mcp"),
            "{hint}"
        );
    }

    /// `--section` takes a command's name (#2796): the name agents reach
    /// for before they've seen the contents.
    #[test]
    fn a_section_is_found_by_a_commands_name() {
        for (wanted, heading) in [
            ("report", "Drafting a bug report"),
            ("verify", "Is this the release?"),
            ("relish agent report", "Drafting a bug report"),
            ("source grep", "Reading the source"),
            ("source_grep", "Reading the source"),
            ("upgrade-check", "Before an upgrade"),
            ("lease take", "Taking turns: leases"),
            ("spec", "Reading the cluster"),
            ("envelope", "The envelope"),
        ] {
            let value = guide_at(8 * 1024, Some(wanted));
            assert_eq!(value["ok"], true, "{wanted}: {value}");
            assert_eq!(value["data"]["sections"][0]["heading"], heading, "{wanted}");
        }
    }

    /// Every `relish agent` command names a section, and every section a
    /// command names is in the chapter.
    #[test]
    fn every_agent_command_has_a_section_that_exists() {
        let ids: Vec<String> = embedded_sections()
            .into_iter()
            .map(|section| section.id)
            .collect();
        for (command, id) in COMMAND_SECTIONS {
            assert!(ids.contains(&id.to_string()), "{command} names {id}");
        }
        for sub in super::super::agent_command().get_subcommands() {
            let name = sub.get_name();
            assert!(
                COMMAND_SECTIONS.iter().any(|(command, _)| *command == name),
                "relish agent {name} has no entry in COMMAND_SECTIONS"
            );
        }
        // And every command as typed, subcommands too, finds its section.
        let all = embedded_sections();
        for summary in commands(&super::super::agent_command()) {
            assert!(
                find_section(&all, &summary.command).is_some(),
                "{} finds no section",
                summary.command
            );
        }
    }

    /// An unknown section's hint starts with the closest one.
    #[test]
    fn an_unknown_section_suggests_the_closest() {
        for (wanted, closest) in [
            ("reprot", "drafting-a-bug-report"),
            ("verfy", "is-this-the-release"),
            ("bug-reports", "drafting-a-bug-report"),
            ("the-envelop", "the-envelope"),
        ] {
            let rendered = run(8 * 1024, Some(wanted), "relish agent guide");
            let value: serde_json::Value = serde_json::from_str(&rendered.json).unwrap();
            assert_eq!(value["error"]["code"], "not_found", "{wanted}");
            let hint = value["error"]["hint"].as_str().unwrap();
            assert!(
                hint.starts_with(&format!("did you mean {closest:?}?")),
                "{wanted}: {hint}"
            );
        }
    }

    /// A section bigger than its budget is cut between paragraphs, never
    /// inside a sentence, and says so: `truncated`, a warning with what it
    /// kept, and a first `next` step that asks for the whole section.
    #[test]
    fn a_section_bigger_than_its_budget_is_cut_between_paragraphs_and_says_so() {
        let original = embedded_sections()
            .into_iter()
            .find(|section| section.id == "through-mcp")
            .unwrap()
            .markdown;
        for budget in [1024, 2048, 4096] {
            let value = guide_at(budget, Some("through-mcp"));
            assert!(value.to_string().len() < budget, "{budget}");
            assert_eq!(value["truncated"], true, "{budget}");
            let kept = value["data"]["sections"][0]["markdown"].as_str().unwrap();
            assert!(original.starts_with(kept), "{budget}: a prefix");
            assert!(
                kept.is_empty() || original[kept.len()..].starts_with("\n\n"),
                "{budget}: cut at a paragraph break: {kept:?}"
            );
            let warning = value["warnings"][0].as_str().unwrap();
            assert!(
                warning.starts_with("guide_section_cut: through-mcp is "),
                "{warning}"
            );
            assert!(
                value["next"][0]["run"]
                    .as_str()
                    .unwrap()
                    .starts_with("relish agent guide --section through-mcp --max-bytes "),
                "{}",
                value["next"]
            );
        }
        let kept = guide_at(4096, Some("through-mcp"))["data"]["sections"][0]["markdown"]
            .as_str()
            .unwrap()
            .len();
        assert!(kept > 1024, "4 KiB keeps most of what fits: {kept}");
    }

    /// Every `--max-bytes N` an answer names, in its `next` steps and its
    /// warnings.
    fn budgets_named(value: &serde_json::Value) -> Vec<usize> {
        let mut texts: Vec<String> = Vec::new();
        for step in value["next"].as_array().into_iter().flatten() {
            texts.push(step["run"].as_str().unwrap_or_default().to_string());
        }
        for warning in value["warnings"].as_array().into_iter().flatten() {
            texts.push(warning.as_str().unwrap_or_default().to_string());
        }
        texts
            .iter()
            .flat_map(|text| text.split("--max-bytes ").skip(1))
            .filter_map(|rest| {
                let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
                digits.parse().ok()
            })
            .collect()
    }

    /// The outline (#1826) and a cut section name a bigger budget, so under
    /// the ceiling `relish mcp` sets (#1829) they never name more than it,
    /// and at the ceiling they name none: asking can't get more.
    #[tokio::test]
    async fn under_a_ceiling_the_guide_never_asks_for_more_than_it() {
        let section = super::super::budget::within_ceiling(2048, async {
            guide_at(1024, Some("through-mcp"))
        })
        .await;
        assert_eq!(budgets_named(&section), [2048], "{section}");
        let section_at = super::super::budget::within_ceiling(2048, async {
            guide_at(2048, Some("through-mcp"))
        })
        .await;
        assert!(budgets_named(&section_at).is_empty(), "{section_at}");

        let outline =
            super::super::budget::within_ceiling(16 * 1024, async { guide_at(8 * 1024, None) })
                .await;
        assert_eq!(budgets_named(&outline), [16 * 1024], "{outline}");
        let outline_at =
            super::super::budget::within_ceiling(8 * 1024, async { guide_at(8 * 1024, None) })
                .await;
        assert!(budgets_named(&outline_at).is_empty(), "{outline_at}");
    }

    /// A blank line inside a code block isn't a paragraph break.
    #[test]
    fn paragraph_breaks_skip_code_blocks() {
        let markdown = "One.\n\n```sh\na\n\nb\n```\n\nTwo.";
        let breaks = paragraph_breaks(markdown);
        let cuts: Vec<&str> = breaks.iter().map(|&end| &markdown[..end]).collect();
        assert_eq!(cuts, ["One.", "One.\n\n```sh\na\n\nb\n```"]);
    }

    /// Every section of the chapter fits MCP's 8 KiB default whole, so
    /// following an outline's `next` never meets a cut section.
    #[test]
    fn every_section_fits_mcps_default_budget_whole() {
        for section in embedded_sections() {
            let value = guide_at(8 * 1024, Some(&section.id));
            assert_eq!(value["truncated"], false, "{} is cut at 8 KiB", section.id);
        }
    }

    #[test]
    fn snapshot_of_the_guide_envelope() {
        let build = BuildInfo {
            version: "0.2.7".to_string(),
            commit: Some("a1b2c3d4e5f60718293a4b5c6d7e8f9012345678".to_string()),
            dirty: None,
            source_digest: None,
        };
        let rendered = render(
            &guide_envelope(FIXTURE_CHAPTER, build),
            super::super::DEFAULT_MAX_BYTES,
            "relish agent guide",
        );
        let value: serde_json::Value = serde_json::from_str(&rendered.json).unwrap();
        insta::assert_json_snapshot!(value);
    }

    #[test]
    fn snapshot_of_the_generated_chapter() {
        insta::assert_snapshot!(artefact(paths::CHAPTER));
    }

    #[test]
    fn snapshot_of_agents_md() {
        insta::assert_snapshot!(artefact(paths::AGENTS_MD));
    }

    #[test]
    fn snapshot_of_llms_txt() {
        insta::assert_snapshot!(artefact(paths::LLMS_TXT));
    }

    #[test]
    fn snapshot_of_the_agents_page_markdown() {
        insta::assert_snapshot!(artefact(paths::AGENTS_PAGE_MARKDOWN));
    }

    #[test]
    fn snapshot_of_the_agents_page_html() {
        insta::assert_snapshot!(artefact(paths::AGENTS_PAGE_HTML));
    }

    /// Undo [`percent_encode`], for checking what a link carries.
    fn percent_decode(text: &str) -> String {
        let bytes = text.as_bytes();
        let mut out = Vec::new();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'%' {
                out.push(u8::from_str_radix(&text[i + 1..i + 3], 16).unwrap());
                i += 3;
            } else {
                out.push(bytes[i]);
                i += 1;
            }
        }
        String::from_utf8(out).unwrap()
    }

    fn query_values<'a>(link: &'a str, key: &str) -> Vec<&'a str> {
        let query = &link[link.find('?').unwrap() + 1..];
        query
            .split('&')
            .filter_map(|pair| pair.strip_prefix(&format!("{key}=")))
            .collect()
    }

    #[test]
    fn every_install_link_starts_the_server_setup_registers() {
        use base64::Engine as _;
        let links = install_links();
        let expected = super::super::setup::MCP_COMMAND_LINE;
        let name = super::super::setup::MCP_SERVER_NAME;

        for cursor in [&links.cursor, &links.cursor_web] {
            assert_eq!(query_values(cursor, "name"), [name]);
            let config = percent_decode(query_values(cursor, "config")[0]);
            let config = base64::engine::general_purpose::STANDARD
                .decode(config)
                .unwrap();
            let config: serde_json::Value = serde_json::from_slice(&config).unwrap();
            assert_eq!(config["command"], expected[0]);
            assert_eq!(config["args"], json!(expected[1..]));
        }
        assert!(
            links
                .cursor
                .starts_with("cursor://anysphere.cursor-deeplink/mcp/install?")
        );

        let vscode: serde_json::Value = serde_json::from_str(&percent_decode(
            links.vscode.strip_prefix("vscode:mcp/install?").unwrap(),
        ))
        .unwrap();
        assert_eq!(vscode["name"], name);
        assert_eq!(vscode["command"], expected[0]);
        assert_eq!(vscode["args"], json!(expected[1..]));
        let redirected = query_values(&links.vscode_web, "url")[0];
        assert_eq!(percent_decode(redirected), links.vscode);

        assert!(links.goose.starts_with("goose://extension?"));
        let mut goose = vec![percent_decode(query_values(&links.goose, "cmd")[0])];
        goose.extend(
            query_values(&links.goose, "arg")
                .into_iter()
                .map(percent_decode),
        );
        assert_eq!(goose, expected);
        assert_eq!(query_values(&links.goose, "id"), [name]);

        assert_eq!(
            links.claude_code,
            format!("claude mcp add {name} -- {}", expected.join(" "))
        );
    }

    #[test]
    fn slugs_follow_github_s_anchors() {
        assert_eq!(
            slug("How Reliaburger is tested"),
            "how-reliaburger-is-tested"
        );
        assert_eq!(
            slug("Text the cluster didn't write"),
            "text-the-cluster-didnt-write"
        );
        assert_eq!(slug("Reading an app's logs"), "reading-an-apps-logs");
    }

    #[test]
    fn the_agents_page_has_a_linkable_section_per_heading_and_the_install_box() {
        let html = artefact(paths::AGENTS_PAGE_HTML);
        for id in ["in-brief", "commands", "sending-us-a-fix"] {
            assert!(
                html.contains(&format!("<section class=\"agents-section\" id=\"{id}\">")),
                "no section {id}"
            );
            assert!(
                html.contains(&format!("<li><a href=\"#{id}\">")),
                "{id} not listed"
            );
            assert!(html.contains(&format!("<a class=\"permalink\" href=\"#{id}\"")));
        }
        let links = install_links();
        for link in [&links.cursor, &links.vscode, &links.goose] {
            assert!(html.contains(&format!("href=\"{}\"", escape_html(link))));
        }
        assert!(html.contains(&format!(
            "<code data-install-command>{}</code>",
            links.claude_code
        )));
        assert!(html.contains("<code>relish</code> 0.2.7 or later"));
        // The install box comes after the intro and before the first section.
        let install = html.find("id=\"add-to-your-agent\"").unwrap();
        assert!(html.find("Intro paragraph.").unwrap() < install);
        assert!(install < html.find("id=\"in-brief\"").unwrap());
    }

    /// The skill lists one row per command, a group's subcommands in its
    /// row, so it costs an agent less on every turn than the chapter's
    /// table, and still names every command.
    #[test]
    fn the_skills_table_has_a_row_per_command_and_names_every_subcommand() {
        let agent = super::super::agent_command();
        let compact = skill_command_table(&agent);
        let full = command_table(&commands(&agent));
        assert!(compact.len() < full.len() * 3 / 4, "{compact}");
        let rows = compact.lines().count() - 2;
        let top = agent
            .get_subcommands()
            .filter(|sub| !sub.is_hide_set() && sub.get_name() != "help")
            .count();
        assert_eq!(rows, top, "{compact}");
        assert!(compact.contains("| `relish agent spec` | "), "{compact}");
        assert!(
            compact
                .contains("| `relish agent source version`, `tree`, `grep`, `show`, `extract` |"),
            "{compact}"
        );
        for summary in commands(&agent) {
            let last = summary.command.rsplit(' ').next().unwrap();
            assert!(compact.contains(last), "{} is missing", summary.command);
        }
    }

    #[test]
    fn snapshot_of_the_skill() {
        insta::assert_snapshot!(artefact(paths::SKILL));
    }

    #[test]
    fn snapshot_of_the_plugin_manifest() {
        insta::assert_snapshot!(artefact(paths::PLUGIN));
    }

    /// The plugin starts the same server `relish agent setup` registers,
    /// with each command's own budget (`--max-bytes 0`): Claude Code has the
    /// window for 24 KiB answers and the guide's whole core, and the server's own
    /// 8 KiB is for small local models (#1687, #1818's review).
    #[test]
    fn the_plugin_starts_the_server_setup_registers() {
        let value: serde_json::Value = serde_json::from_str(&artefact(paths::PLUGIN_MCP)).unwrap();
        let server = &value["mcpServers"][super::super::setup::MCP_SERVER_NAME];
        let mut line = vec![server["command"].as_str().unwrap()];
        line.extend(
            server["args"]
                .as_array()
                .unwrap()
                .iter()
                .map(|a| a.as_str().unwrap()),
        );
        let mut expected = super::super::setup::MCP_COMMAND_LINE.to_vec();
        expected.extend(["--max-bytes", "0"]);
        assert_eq!(line, expected);
    }

    #[test]
    fn snapshot_of_the_marketplace() {
        insta::assert_snapshot!(artefact(paths::MARKETPLACE));
    }

    #[test]
    fn llms_txt_links_every_website_copy() {
        let llms = artefact(paths::LLMS_TXT);
        assert!(llms.contains("\n## Website\n"));
        assert!(llms.contains("- [Reliaburger](https://reliaburger.com/index.md)"));
        assert!(llms.contains(
            "- [Reliaburger compared with Nomad](https://reliaburger.com/compare/nomad.md)"
        ));
    }

    /// An agent asked how to deploy something learns most from a worked
    /// example, so the gallery is among the first links (#2559).
    #[test]
    fn llms_txt_starts_with_the_worked_examples_when_the_site_has_them() {
        let llms = artefact(paths::LLMS_TXT);
        let start = &llms[llms.find("## Start here").unwrap()..llms.find("## Manual").unwrap()];
        assert!(start.contains("- [Worked examples](https://reliaburger.com/examples/index.md): "));
        let manual = fixture_manual();
        let without = generate(
            &Inputs {
                chapter: FIXTURE_CHAPTER,
                agents_md: FIXTURE_AGENTS_MD,
                manual: &manual,
                version: "0.2.7",
                site: &[],
            },
            &fixture_agent(),
        )
        .unwrap();
        let llms = &without
            .iter()
            .find(|artefact| artefact.path == paths::LLMS_TXT)
            .unwrap()
            .contents;
        assert!(!llms.contains("Worked examples"));
    }

    #[test]
    fn the_website_serves_the_plugins_skill_byte_for_byte() {
        assert_eq!(artefact(paths::SITE_SKILL), artefact(paths::SKILL));
    }

    #[test]
    fn the_skill_index_names_the_skill_with_the_digest_of_its_bytes() {
        let index: serde_json::Value = serde_json::from_str(&artefact(paths::SKILL_INDEX)).unwrap();
        assert_eq!(index["$schema"], SKILL_INDEX_SCHEMA);
        let skills = index["skills"].as_array().unwrap();
        assert_eq!(skills.len(), 1);
        let entry = &skills[0];
        assert_eq!(entry["name"], SKILL_NAME);
        assert_eq!(entry["type"], "skill-md");
        assert_eq!(
            entry["url"], "/.well-known/agent-skills/reliaburger/SKILL.md",
            "served beside the index, where the site copy is"
        );
        assert!(
            paths::SITE_SKILL.ends_with(entry["url"].as_str().unwrap()),
            "the URL is the site copy's path"
        );
        let skill = artefact(paths::SITE_SKILL);
        assert_eq!(entry["digest"], sha256_digest(skill.as_bytes()));
        let digest = entry["digest"].as_str().unwrap();
        let hex = digest.strip_prefix("sha256:").unwrap();
        assert_eq!(hex.len(), 64);
        assert!(
            hex.chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
        );
        // The RFC says the description should match the skill's own.
        let front = skill.split("\n---\n").next().unwrap();
        let description: String = front
            .lines()
            .find_map(|line| line.strip_prefix("description: "))
            .map(|quoted| serde_json::from_str(quoted).unwrap())
            .unwrap();
        assert_eq!(entry["description"], description.as_str());
    }

    #[test]
    fn a_changed_skill_changes_the_index_digest() {
        let manual = fixture_manual();
        let edited = FIXTURE_CHAPTER.replace("first.**", "first, always.**");
        let changed = generate(
            &Inputs {
                chapter: &edited,
                agents_md: FIXTURE_AGENTS_MD,
                manual: &manual,
                version: "0.2.7",
                site: &fixture_site(),
            },
            &fixture_agent(),
        )
        .unwrap();
        let stale = stale_paths(&changed, |path| Some(artefact(path)));
        assert!(stale.contains(&paths::SKILL_INDEX), "{stale:?}");
        assert!(stale.contains(&paths::SITE_SKILL), "{stale:?}");
    }

    /// The registry entry describes the server `relish mcp` really is: the
    /// same command line `relish agent setup` registers, over stdio, with
    /// exactly the tools the server offers by default.
    #[test]
    fn the_registry_entry_lists_exactly_the_tools_relish_mcp_serves() {
        let entry = generate(
            &Inputs {
                chapter: FIXTURE_CHAPTER,
                agents_md: FIXTURE_AGENTS_MD,
                manual: &fixture_manual(),
                version: "0.2.7",
                site: &[],
            },
            &agent_command(),
        )
        .unwrap()
        .into_iter()
        .find(|artefact| artefact.path == paths::MCP_SERVER)
        .unwrap();
        let value: serde_json::Value = serde_json::from_str(&entry.contents).unwrap();
        assert_eq!(value["name"], MCP_REGISTRY_NAME);
        assert_eq!(value["version"], "0.2.7");
        assert!(MCP_DESCRIPTION.chars().count() <= MCP_DESCRIPTION_MAX);
        assert!(
            value.get("packages").is_none(),
            "promotion adds the packages, once the bundles exist"
        );
        let provided = &value["_meta"]["io.modelcontextprotocol.registry/publisher-provided"];
        assert_eq!(provided["transport"], "stdio");
        assert_eq!(provided["readOnly"], true);
        let command: Vec<&str> = provided["command"]
            .as_array()
            .unwrap()
            .iter()
            .map(|word| word.as_str().unwrap())
            .collect();
        assert_eq!(command, super::super::setup::MCP_COMMAND_LINE);
        let listed: Vec<&str> = provided["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool.as_str().unwrap())
            .collect();
        let server = crate::relish::mcp::Server::new(&Default::default()).unwrap();
        let served: Vec<String> = server
            .tools()
            .iter()
            .map(|tool| tool.name.to_string())
            .collect();
        assert_eq!(listed, served);
        for excluded in crate::relish::mcp::tools::EXCLUDED {
            let name = crate::relish::mcp::tools::tool_name(excluded.command);
            assert!(!listed.contains(&name.as_str()), "{name} is excluded");
        }
    }

    #[test]
    fn snapshot_of_the_skill_index() {
        insta::assert_snapshot!(artefact(paths::SKILL_INDEX));
    }

    #[test]
    fn snapshot_of_the_registry_entry() {
        insta::assert_snapshot!(artefact(paths::MCP_SERVER));
    }

    /// The MCP Bundle's manifest starts the `relish` inside the bundle as
    /// `relish mcp`, over stdio, and lists exactly the tools that server
    /// offers by default, as the registry entry does.
    #[test]
    fn the_bundle_manifest_runs_the_bundled_relish_mcp_with_the_served_tools() {
        let manifest = generate(
            &Inputs {
                chapter: FIXTURE_CHAPTER,
                agents_md: FIXTURE_AGENTS_MD,
                manual: &fixture_manual(),
                version: "0.2.7",
                site: &[],
            },
            &agent_command(),
        )
        .unwrap()
        .into_iter()
        .find(|artefact| artefact.path == paths::MCPB_MANIFEST)
        .unwrap();
        let value: serde_json::Value = serde_json::from_str(&manifest.contents).unwrap();
        assert_eq!(value["manifest_version"], MCPB_MANIFEST_VERSION);
        assert_eq!(value["version"], "0.2.7");
        assert_eq!(value["description"], MCP_DESCRIPTION);
        let server = &value["server"];
        assert_eq!(server["type"], "binary");
        assert_eq!(server["entry_point"], MCPB_ENTRY_POINT);
        assert_eq!(
            server["mcp_config"]["command"],
            format!("${{__dirname}}/{MCPB_ENTRY_POINT}")
        );
        let args: Vec<&str> = server["mcp_config"]["args"]
            .as_array()
            .unwrap()
            .iter()
            .map(|word| word.as_str().unwrap())
            .collect();
        assert_eq!(args, &super::super::setup::MCP_COMMAND_LINE[1..]);
        let listed: Vec<&str> = value["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["name"].as_str().unwrap())
            .collect();
        let served = crate::relish::mcp::Server::new(&Default::default()).unwrap();
        let served: Vec<String> = served
            .tools()
            .iter()
            .map(|tool| tool.name.to_string())
            .collect();
        assert_eq!(listed, served);
        assert!(
            value["tools"]
                .as_array()
                .unwrap()
                .iter()
                .all(|tool| !tool["description"].as_str().unwrap().is_empty())
        );
        assert_eq!(
            value["compatibility"]["platforms"],
            serde_json::json!(["darwin", "linux"]),
            "release packaging narrows this to one platform per bundle"
        );
    }

    /// #1695: the bundle asks for nothing by default. Its two settings are
    /// optional and empty, so a bundle nobody configured uses relish's
    /// current context, and the token one asks for a read-only token only.
    #[test]
    fn the_bundle_takes_an_optional_endpoint_and_read_only_token() {
        let value: serde_json::Value =
            serde_json::from_str(&artefact(paths::MCPB_MANIFEST)).unwrap();
        let settings = value["user_config"].as_object().unwrap();
        assert_eq!(
            settings.keys().map(String::as_str).collect::<Vec<_>>(),
            ["endpoint", "token"]
        );
        for (name, setting) in settings {
            assert_eq!(setting["type"], "string", "{name}");
            assert_eq!(setting["required"], false, "{name}");
            assert_eq!(setting["default"], "", "{name}");
            assert!(setting["title"].as_str().unwrap().contains("(optional)"));
            let words = format!("{} {}", setting["title"], setting["description"]);
            assert!(!words.to_lowercase().contains("admin"), "{name}: {words}");
        }
        let endpoint = &settings["endpoint"];
        assert!(endpoint.get("sensitive").is_none());
        assert!(
            endpoint["description"]
                .as_str()
                .unwrap()
                .contains("Leave it empty to use relish's current context")
        );
        let token = &settings["token"];
        assert_eq!(token["sensitive"], true);
        assert!(token["title"].as_str().unwrap().starts_with("Read-only"));
        let description = token["description"].as_str().unwrap();
        assert!(
            description.contains(READ_ONLY_TOKEN_COMMAND),
            "{description}"
        );
        assert!(description.contains(&format!(
            "{REPOSITORY}/blob/main/docs/manual/{CHAPTER_FILE}#a-read-only-token"
        )));
        assert_eq!(
            value["server"]["mcp_config"]["env"],
            serde_json::json!({
                "RELIABURGER_ENDPOINT": "${user_config.endpoint}",
                "RELIABURGER_TOKEN": "${user_config.token}",
            })
        );
    }

    /// #1695, decision (d): an unconfigured bundle uses the current context,
    /// which may hold an admin token, so the bundle's description says so in
    /// one line and says how to make a read-only one instead.
    #[test]
    fn the_bundle_description_warns_that_an_empty_token_may_mean_admin() {
        let value: serde_json::Value =
            serde_json::from_str(&artefact(paths::MCPB_MANIFEST)).unwrap();
        let long = value["long_description"].as_str().unwrap();
        let advice = long.lines().last().unwrap();
        assert!(advice.contains("admin"), "{advice}");
        assert!(advice.contains(READ_ONLY_TOKEN_COMMAND), "{advice}");
        assert!(advice.contains("token setting"), "{advice}");
        assert!(long.starts_with(MCP_DESCRIPTION), "{long}");
    }

    #[test]
    fn snapshot_of_the_bundle_manifest() {
        insta::assert_snapshot!(artefact(paths::MCPB_MANIFEST));
    }
}
