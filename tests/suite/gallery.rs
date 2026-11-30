//! The worked-examples gallery (#2559): one page per common shape, each with
//! its whole config, the commands and what they print.
//!
//! People ask their agent how to deploy something, and an agent recommends
//! what it has seen working. So every example here is checked against the
//! code, the way `documented_manifests` checks the manual's:
//!
//! - every config on a page passes `relish lint` (a batch manifest,
//!   `relish batch submit --dry-run`), with no warnings, the Kubernetes
//!   YAML included;
//! - every `relish` command parses with the real CLI and exists in the
//!   release `install.sh` installs;
//! - every output headed `OUTPUT` comes from a command that needs no
//!   cluster, and the test runs it and compares, byte for byte. Output from
//!   a cluster is headed `ON YOUR CLUSTER` and can't be run here.
//!
//! A page shows each part in a `.terminal` box whose heading names it:
//!
//! ```html
//! <div class="terminal"><div class="terminal-heading">FILE <span>db.toml</span></div>
//! <pre><code class="language-toml">…</code></pre></div>
//! ```
//!
//! `FILE` names a file to save, `RUN` holds commands, `OUTPUT` and
//! `ON YOUR CLUSTER` name the command whose output follows. The `language-`
//! class makes each block a fenced block of that language in the page's
//! Markdown copy, where `documented_manifests` finds the TOML too.

use std::collections::BTreeMap;
use std::path::Path;

use super::website::{decode, parses, read, released_cli, repository, strip_tags};
use crate::isolated_relish::relish_command;

/// The gallery's directory, relative to the repository root.
const GALLERY: &str = "docs/website/examples";

/// The shapes the gallery has to cover, by page.
const SHAPES: &[&str] = &[
    "web-app-with-postgres",
    "worker-with-a-queue",
    "cron-job",
    "static-site",
    "from-kubernetes",
    "batch-array",
];

/// One `.terminal` box on a page.
#[derive(Debug, Clone)]
struct Block {
    /// The heading's first words: `FILE`, `RUN`, `OUTPUT` or
    /// `ON YOUR CLUSTER`.
    kind: String,
    /// The heading's `<span>`: a file name, a shell, or a command.
    label: String,
    /// The code's `language-` class.
    language: String,
    /// The code, tags stripped and entities decoded.
    body: String,
}

/// Every example page in the gallery, without `.html`, sorted.
fn example_pages() -> Vec<String> {
    let mut pages: Vec<String> = std::fs::read_dir(repository().join(GALLERY))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter_map(|name| name.strip_suffix(".html").map(str::to_string))
        .filter(|name| name != "index")
        .collect();
    pages.sort();
    pages
}

fn page(name: &str) -> String {
    read(&format!("{GALLERY}/{name}.html"))
}

/// The `.terminal` boxes of `html`, in page order.
fn blocks(html: &str) -> Vec<Block> {
    let mut found = Vec::new();
    for part in html.split("<div class=\"terminal\">").skip(1) {
        let heading_start = part
            .find("<div class=\"terminal-heading\">")
            .expect("a terminal without a heading")
            + "<div class=\"terminal-heading\">".len();
        let heading = &part[heading_start..];
        let heading = &heading[..heading.find("</div>").unwrap()];
        let (kind, label) = heading
            .split_once("<span>")
            .expect("a terminal heading without a <span>");
        let label = &label[..label.find("</span>").unwrap()];
        let code_start = part
            .find("<pre><code class=\"language-")
            .expect("a terminal without <pre><code class=\"language-…\">")
            + "<pre><code class=\"language-".len();
        let code = &part[code_start..];
        let (language, code) = code.split_once("\">").unwrap();
        let code = &code[..code.find("</code></pre>").unwrap()];
        found.push(Block {
            kind: decode(&strip_tags(kind)),
            label: decode(&strip_tags(label)),
            language: language.to_string(),
            body: decode(&strip_tags(code)),
        });
    }
    found
}

/// The files a page asks you to save, by name.
fn files(blocks: &[Block]) -> BTreeMap<String, String> {
    blocks
        .iter()
        .filter(|block| block.kind == "FILE")
        .map(|block| (block.label.clone(), format!("{}\n", block.body)))
        .collect()
}

/// Every `relish …` command in a page's `RUN` blocks. A line can pipe into
/// `relish`, as `printf %s … | relish secret encrypt` does.
fn commands(blocks: &[Block]) -> Vec<String> {
    blocks
        .iter()
        .filter(|block| block.kind == "RUN")
        .flat_map(|block| block.body.lines())
        .flat_map(|line| line.split(" | "))
        .map(str::trim)
        .filter(|command| command.starts_with("relish "))
        .map(str::to_string)
        .collect()
}

/// `command` without a trailing `> FILE`, and the file.
fn redirect(command: &str) -> (&str, Option<&str>) {
    match command.split_once(" > ") {
        Some((command, file)) => (command.trim(), Some(file.trim())),
        None => (command, None),
    }
}

/// Whether `command` needs no cluster, so this test can run it.
fn runs_without_a_cluster(command: &str) -> bool {
    let (command, _) = redirect(command);
    ["relish lint ", "relish import ", "relish compile "]
        .iter()
        .any(|prefix| command.starts_with(prefix))
        || command.ends_with(" --dry-run")
}

/// A port nothing listens on, so a `relish` that looks for a cluster finds
/// none at once instead of asking the developer's.
fn closed_endpoint() -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    format!("http://127.0.0.1:{port}")
}

/// What running `command` in `directory` prints: standard error, then
/// standard output, as a terminal shows them when the error comes first.
/// With a `> FILE`, standard output goes to the file instead. Fails unless
/// `relish` succeeds.
fn run(command: &str, directory: &Path, home: &Path) -> (String, Option<(String, String)>) {
    let (command, target) = redirect(command);
    let words = super::website::shell_words(command);
    let output = relish_command(home)
        .args(&words[1..])
        .current_dir(directory)
        .env("RELIABURGER_ENDPOINT", closed_endpoint())
        .output()
        .unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        output.status.success(),
        "`{command}` failed:\n{stderr}{stdout}"
    );
    match target {
        Some(file) => (stderr, Some((file.to_string(), stdout))),
        None => (format!("{stderr}{stdout}"), None),
    }
}

#[test]
fn the_gallery_has_a_page_for_each_common_shape() {
    let pages = example_pages();
    for shape in SHAPES {
        assert!(
            pages.iter().any(|page| page == shape),
            "{GALLERY} has no {shape}.html"
        );
    }
    let index = read(&format!("{GALLERY}/index.html"));
    for page in &pages {
        assert!(
            index.contains(&format!("href=\"./{page}\"")),
            "the gallery's index doesn't link {page}"
        );
        assert!(
            self::page(page).contains("href=\"./\""),
            "{page} doesn't link back to the gallery"
        );
    }
}

#[test]
fn the_homepage_links_the_gallery() {
    let homepage = read("docs/website/index.html");
    assert!(homepage.contains("<a href=\"./examples/\">"));
}

#[test]
fn every_example_shows_its_config_its_commands_and_what_they_print() {
    for name in example_pages() {
        let blocks = blocks(&page(&name));
        for kind in ["FILE", "RUN", "OUTPUT"] {
            assert!(
                blocks.iter().any(|block| block.kind == kind),
                "{name} has no {kind} block"
            );
        }
        for block in &blocks {
            let language = match block.kind.as_str() {
                "FILE" => ["toml", "yaml"].as_slice(),
                "RUN" => ["sh"].as_slice(),
                "OUTPUT" | "ON YOUR CLUSTER" => ["text"].as_slice(),
                other => panic!("{name}: a block headed {other:?}"),
            };
            assert!(
                language.contains(&block.language.as_str()),
                "{name}: a {} block in language-{}",
                block.kind,
                block.language
            );
            assert!(!block.body.trim().is_empty(), "{name}: an empty block");
        }
    }
}

/// Every file passes the check `relish` itself makes, and the shown
/// commands use each one.
#[test]
fn every_example_config_passes_relish_lint() {
    let home = tempfile::tempdir().unwrap();
    let mut checked = 0;
    for name in example_pages() {
        let blocks = blocks(&page(&name));
        let directory = tempfile::tempdir().unwrap();
        let commands = commands(&blocks).join("\n");
        for (file, contents) in files(&blocks) {
            std::fs::write(directory.path().join(&file), &contents).unwrap();
            assert!(commands.contains(&file), "{name}: no command uses {file}");
        }
        for (file, contents) in files(&blocks) {
            let manifest = contents.lines().any(|line| line == "[[cohort]]");
            let check = if manifest {
                format!("relish batch submit {file} --dry-run")
            } else {
                format!("relish lint {file}")
            };
            let (printed, _) = run(&check, directory.path(), home.path());
            // Warnings go to stderr, which `run` puts first. A Kubernetes
            // YAML file prints its conversion report there too, which is
            // what it's for, so look for the warnings by their prefix.
            if !manifest {
                assert!(
                    !printed.lines().any(|line| line.starts_with("warning: ")),
                    "{name}: `{check}` warned:\n{printed}"
                );
                assert!(
                    printed
                        .lines()
                        .any(|line| line.starts_with("config valid: ")),
                    "{name}: `{check}` didn't say the config is valid:\n{printed}"
                );
            }
            checked += 1;
        }
    }
    assert!(checked >= SHAPES.len(), "checked only {checked} files");
}

#[test]
fn every_example_command_parses_and_is_in_the_installed_release() {
    let released = released_cli();
    let mut failures = Vec::new();
    for name in example_pages() {
        let commands = commands(&blocks(&page(&name)));
        assert!(commands.len() >= 2, "{name} shows too few commands");
        for command in commands {
            let (command, _) = redirect(&command);
            if let Err(error) = parses(command) {
                failures.push(format!("{name}: `{command}`: {error}"));
            }
            if let Err(rejection) = released.check(command) {
                failures.push(format!(
                    "{name}: `{command}` isn't in {}: {rejection}",
                    released.version()
                ));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// Output headed `OUTPUT` is what the command prints: the test runs it in a
/// directory holding the page's files and compares. A command that writes
/// a file (`relish import … > app.toml`) must write the page's copy of it.
#[test]
fn every_output_is_what_relish_prints() {
    let home = tempfile::tempdir().unwrap();
    let mut compared = 0;
    for name in example_pages() {
        let blocks = blocks(&page(&name));
        let directory = tempfile::tempdir().unwrap();
        let files = files(&blocks);
        for (file, contents) in &files {
            std::fs::write(directory.path().join(file), contents).unwrap();
        }
        let commands = commands(&blocks);
        for block in blocks.iter().filter(|block| block.kind == "OUTPUT") {
            let shown = &block.label;
            assert!(
                commands.contains(shown),
                "{name}: output of `{shown}`, which no RUN block has"
            );
            assert!(
                runs_without_a_cluster(shown),
                "{name}: `{shown}` needs a cluster, so head its output ON YOUR CLUSTER"
            );
            let (printed, written) = run(shown, directory.path(), home.path());
            assert_eq!(
                block.body.trim_end(),
                printed.trim_end(),
                "{name}: what `{shown}` prints"
            );
            if let Some((file, contents)) = written {
                assert_eq!(
                    files.get(&file).map(String::as_str),
                    Some(contents.as_str()),
                    "{name}: `{shown}` writes a different {file} from the page's"
                );
            }
            compared += 1;
        }
    }
    assert!(compared >= SHAPES.len(), "compared only {compared} outputs");
}

/// The static site's `curl` output, which needs a cluster to run, is the
/// page its config mounts: the page shows the file it would serve. Serving
/// it for real takes nginx in a container, which the portable suite can't
/// start.
#[test]
fn the_static_sites_curl_output_is_the_page_its_config_mounts() {
    let blocks = blocks(&page("static-site"));
    let files = files(&blocks);
    let config = reliaburger::config::Config::parse(&files["site.toml"]).unwrap();
    let content = config.app["site"].config_file[0].content.clone().unwrap();
    let served = blocks
        .iter()
        .find(|block| block.kind == "ON YOUR CLUSTER" && block.label.starts_with("curl "))
        .expect("the page shows what curl prints");
    assert_eq!(served.body.trim_end(), content.trim_end());
}
