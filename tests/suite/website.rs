//! Keep the five-minute tour honest (Z5.4).
//!
//! The homepage (`docs/website/index.html`, commands marked `data-tour`) and
//! the manual chapter (`docs/manual/08_five-minute-tour.md`, lines in its
//! ```sh blocks) show the same tour. Every `relish …` line in them must parse
//! with the real CLI definition: we run the compiled binary with
//! `RELISH_PARSE_ONLY=1`, which parses the arguments and exits without doing
//! anything. The two copies must list the same commands, and the demo app
//! the tour builds must exist and be published by the Pages workflow.
//!
//! `scripts/ci/select-jobs.sh` counts `docs/website/index.html` as code so an
//! edit to the page alone still runs this test.

use std::path::{Path, PathBuf};
use std::process::Command;

/// Tour commands that describe CLI behaviour still being built on other
/// branches. Each must FAIL to parse today; once it parses, the test fails
/// and asks for its entry to be removed, so an exemption can't outlive its
/// reason.
const PENDING: &[(&str, &str)] = &[];

const DEMO_MANIFEST_PENDING: bool = false;

/// The one-line install names its mode: without one the installer only
/// explains the choices (#670).
const INSTALL_LINE: &str = "curl -fsSL https://reliaburger.com/install.sh | sh -s -- --laptop";
/// The prompt the page gives a person to paste into their agent, in the hero
/// and in the install section's first tab.
const AGENT_PROMPT: &str =
    "Set up a Reliaburger cluster for me. Start at https://reliaburger.com/agents.";
/// The Kubernetes demo the manual's Kubernetes chapter applies. The tour
/// used it until 0.2.3 (#1343); the site still publishes it.
const DEMO_URL: &str = "https://reliaburger.com/demo/podinfo.yaml";
const DEMO_SOURCE: &str = "examples/kubernetes/podinfo.yaml";

pub(crate) fn repository() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

pub(crate) fn read(path: &str) -> String {
    std::fs::read_to_string(repository().join(path)).unwrap()
}

/// The text of every `<code data-tour>` element, tags stripped and entities
/// decoded, so `<var>NODE</var>` reads as `NODE`.
fn homepage_commands() -> Vec<String> {
    let page = read("docs/website/index.html");
    let mut commands = Vec::new();
    let mut rest = page.as_str();
    while let Some(start) = rest.find("<code data-tour>") {
        rest = &rest[start + "<code data-tour>".len()..];
        let end = rest.find("</code>").expect("unterminated tour command");
        commands.push(decode(&strip_tags(&rest[..end])));
        rest = &rest[end..];
    }
    commands
}

pub(crate) fn strip_tags(html: &str) -> String {
    let mut text = String::new();
    let mut in_tag = false;
    for character in html.chars() {
        match character {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => text.push(character),
            _ => {}
        }
    }
    text
}

pub(crate) fn decode(text: &str) -> String {
    text.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&amp;", "&")
        .trim()
        .to_string()
}

/// Every non-comment line inside the chapter's ```sh blocks.
fn manual_commands() -> Vec<String> {
    let chapter = read("docs/manual/08_five-minute-tour.md");
    let mut commands = Vec::new();
    let mut in_block = false;
    for line in chapter.lines() {
        match line.trim() {
            "```sh" => in_block = true,
            "```" => in_block = false,
            text if in_block && !text.is_empty() && !text.starts_with('#') => {
                commands.push(text.to_string())
            }
            _ => {}
        }
    }
    commands
}

fn relish_lines(commands: &[String]) -> Vec<String> {
    let mut lines: Vec<String> = commands
        .iter()
        .filter(|command| command.starts_with("relish "))
        .cloned()
        .collect();
    lines.sort();
    lines.dedup();
    lines
}

/// A command line split into words as a shell would for the commands the
/// site shows: on whitespace, with a double-quoted string as one word.
pub(crate) fn shell_words(command: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut quoted = false;
    for c in command.chars() {
        match c {
            '"' => quoted = !quoted,
            c if c.is_whitespace() && !quoted => {
                if !word.is_empty() {
                    words.push(std::mem::take(&mut word));
                }
            }
            c => word.push(c),
        }
    }
    if !word.is_empty() {
        words.push(word);
    }
    words
}

pub(crate) fn parses(command: &str) -> Result<(), String> {
    let arguments: Vec<String> = shell_words(command).into_iter().skip(1).collect();
    let output = Command::new(env!("CARGO_BIN_EXE_relish"))
        .args(&arguments)
        .env("RELISH_PARSE_ONLY", "1")
        .env_remove("RELIABURGER_TOKEN")
        .env_remove("RELIABURGER_CA_CERT")
        .env_remove("RELIABURGER_ENDPOINT")
        .output()
        .unwrap();
    if output.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).into_owned())
    }
}

#[test]
fn every_tour_command_parses_with_the_real_cli() {
    let mut commands = relish_lines(&homepage_commands());
    commands.extend(relish_lines(&manual_commands()));
    commands.sort();
    commands.dedup();
    assert!(
        commands.len() >= 10,
        "found only {commands:?}; did the markup change?"
    );

    let mut failures = Vec::new();
    for command in &commands {
        let pending = PENDING.iter().find(|(line, _)| line == command);
        match (parses(command), pending) {
            (Ok(()), None) | (Err(_), Some(_)) => {}
            (Err(error), None) => failures.push(format!("{command}\n{error}")),
            (Ok(()), Some((_, item))) => failures.push(format!(
                "{command} parses now; remove its {item} entry from PENDING in tests/suite/website.rs"
            )),
        }
    }
    for (line, item) in PENDING {
        if !commands.iter().any(|command| command == line) {
            failures.push(format!(
                "PENDING lists {line:?} ({item}) but the tour no longer uses it"
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

/// The text of every `<code data-netboot>` element: the netboot section's
/// commands, with any leading `sudo` dropped.
fn netboot_commands() -> Vec<String> {
    let page = read("docs/website/index.html");
    let mut commands = Vec::new();
    let mut rest = page.as_str();
    while let Some(start) = rest.find("<code data-netboot>") {
        rest = &rest[start + "<code data-netboot>".len()..];
        let end = rest.find("</code>").expect("unterminated netboot command");
        let command = decode(&strip_tags(&rest[..end]));
        commands.push(
            command
                .strip_prefix("sudo ")
                .unwrap_or(&command)
                .to_string(),
        );
        rest = &rest[end..];
    }
    commands
}

#[test]
fn every_netboot_command_parses_with_the_real_cli() {
    let commands = netboot_commands();
    assert!(
        commands.len() >= 5,
        "found only {commands:?}; did the markup change?"
    );
    let failures: Vec<String> = commands
        .iter()
        .filter_map(|command| {
            parses(command)
                .err()
                .map(|error| format!("{command}\n{error}"))
        })
        .collect();
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

/// The netboot recording is on show, like the tour's, its file is on the
/// site, and only the commands fold.
#[test]
fn the_netboot_recording_is_always_visible_and_only_its_commands_fold() {
    let page = read("docs/website/index.html");
    let figure = page
        .find("id=\"netboot-recording\"")
        .expect("no netboot recording");
    assert!(
        !details_ranges(&page)
            .iter()
            .any(|range| range.contains(&figure)),
        "the netboot recording sits inside a <details>"
    );
    let fold = page
        .find("id=\"netboot-commands\"")
        .expect("no netboot commands");
    assert!(
        fold > figure,
        "the netboot commands come after the recording"
    );
    assert!(
        repository()
            .join("docs/website/assets/netboot.cast")
            .is_file(),
        "docs/website/assets/netboot.cast is missing"
    );
}

#[test]
fn homepage_and_manual_show_the_same_tour() {
    let homepage = homepage_commands();
    let manual = manual_commands();
    // The page also points at the chapter itself; the chapter doesn't need to.
    let mut steps = relish_lines(&homepage);
    steps.retain(|command| command != "relish manual tour");
    assert_eq!(steps, relish_lines(&manual));
    assert_eq!(homepage.first().map(String::as_str), Some(INSTALL_LINE));
    assert_eq!(manual.first().map(String::as_str), Some(INSTALL_LINE));
    assert!(
        repository().join("docs/website/install.sh").is_file(),
        "the install line fetches /install.sh from the site"
    );
}

/// Every place that shows someone how to pipe the installer to a shell
/// names a mode, `--laptop` or `--install-only`. A bare `| sh` now only
/// prints the choices, so a page showing one would leave its reader with
/// nothing installed (#670).
#[test]
fn every_shown_install_line_names_a_mode() {
    let mut pages = vec![
        "README.md".to_string(),
        "docs/website/index.html".to_string(),
        "docs/website/README.md".to_string(),
        "scripts/demo/tour.sh".to_string(),
        "scripts/release/install.sh.in".to_string(),
    ];
    for directory in ["docs", "docs/manual", "docs/book"] {
        for entry in std::fs::read_dir(repository().join(directory)).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_some_and(|extension| extension == "md") {
                let relative = path.strip_prefix(repository()).unwrap();
                pages.push(relative.to_string_lossy().into_owned());
            }
        }
    }
    let mut failures = Vec::new();
    for page in &pages {
        for (number, line) in read(page).lines().enumerate() {
            let Some(at) = line.find("reliaburger.com/install.sh |") else {
                continue;
            };
            let rest = &line[at..];
            if !["--laptop", "--install-only", "--ssh"]
                .iter()
                .any(|mode| rest.contains(&format!("sh -s -- {mode}")))
            {
                failures.push(format!("{page}:{}: {}", number + 1, line.trim()));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "these install lines name no mode; add `sh -s -- --laptop`, `--ssh` or `--install-only`:\n{}",
        failures.join("\n")
    );
}

/// The recording's script (`scripts/demo/tour.sh`) reads its commands from
/// the page, and knows how to run and wait for each one. A command added to
/// the tour must be taught to the script too, or the recording drifts.
#[test]
fn the_recording_script_knows_every_tour_command() {
    let output = Command::new("bash")
        .arg(repository().join("scripts/demo/tour.sh"))
        .arg("--check")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn manual_tour_opens_the_tour_chapter() {
    use reliaburger::relish::manual::{assets, find_chapter};
    let chapters = assets::chapters();
    let index = find_chapter(&chapters, "tour").unwrap();
    assert_eq!(chapters[index].file, "08_five-minute-tour.md");
}

#[test]
fn the_demo_manifest_is_published_from_the_tested_example() {
    assert!(read("docs/manual/09_kubernetes.md").contains(DEMO_URL));
    let workflow = read(".github/workflows/static.yml");
    assert!(
        workflow.contains(&format!("cp {DEMO_SOURCE} docs/website/demo/podinfo.yaml")),
        "the Pages workflow must copy {DEMO_SOURCE} to demo/podinfo.yaml"
    );
    let exists = Path::new(&repository()).join(DEMO_SOURCE).is_file();
    if DEMO_MANIFEST_PENDING {
        assert!(
            !exists,
            "{DEMO_SOURCE} exists now; set DEMO_MANIFEST_PENDING to false (Z1.5)"
        );
    } else {
        assert!(exists, "{DEMO_SOURCE} is missing");
    }
}

const BURGER_URL: &str = "https://reliaburger.com/demo/burger.tar.gz";
const BURGER_SOURCE: &str = "examples/demo/burger";
const BURGER_PACK: &str = "tar -czf docs/website/demo/burger.tar.gz -C examples/demo burger";
/// What the served tarball carries: the demo app's source and nothing else.
/// `burger` itself is `go build`'s output, ignored by version control, so a
/// local build doesn't fail this.
const BURGER_FILES: &[&str] = &[
    "Dockerfile",
    "batch.go",
    "batch_test.go",
    "burger.toml",
    "cheese-v2.toml",
    "counter.go",
    "counter_test.go",
    "go.mod",
    "jobs.toml",
    "layer.go",
    "layer_test.go",
    "main.go",
    "metrics.go",
    "metrics_test.go",
    "patty-v3.toml",
    "render.go",
    "render_test.go",
    "till.go",
    "till.toml",
    "till_test.go",
    "triple-patty.toml",
];

/// The burger's layers, top to bottom: one app each, named as the counter
/// asks for them (`layerOrder` in `layer.go`).
const BURGER_LAYERS: &[&str] = &[
    "top-bun",
    "lettuce",
    "tomato",
    "cheese",
    "patty",
    "bottom-bun",
];

fn burger_config(file: &str) -> reliaburger::config::Config {
    reliaburger::config::Config::from_file(&repository().join(BURGER_SOURCE).join(file)).unwrap()
}

fn burger_files_on_disk() -> Vec<String> {
    let mut files: Vec<String> = std::fs::read_dir(repository().join(BURGER_SOURCE))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| name != "burger")
        .collect();
    files.sort();
    files
}

/// The tour's build step downloads `demo/burger.tar.gz`. Like the podinfo
/// manifest, it isn't committed: the Pages workflow packs it from
/// `examples/demo/burger` at deploy time, so the site serves the directory CI
/// dry-runs (`tests/examples.rs`) and `relish manual examples` ships.
#[test]
fn the_demo_app_is_published_from_the_tested_example() {
    assert!(read("docs/website/index.html").contains(BURGER_URL));
    assert!(read("docs/manual/08_five-minute-tour.md").contains(BURGER_URL));
    let workflow = read(".github/workflows/static.yml");
    assert!(
        workflow.contains(BURGER_PACK),
        "the Pages workflow must pack {BURGER_SOURCE} as demo/burger.tar.gz"
    );
    assert_eq!(burger_files_on_disk(), BURGER_FILES);

    let config = burger_config("burger.toml");
    let build = &config.build["burger"];
    assert_eq!(build.context, Path::new("."));
    assert_eq!(build.destination, "pickle://burger:v1");
    // One image plays every part: each app runs what the build pushed, by
    // the bare name nodes resolve through Pickle.
    let mut apps: Vec<&str> = config.app.keys().map(String::as_str).collect();
    apps.sort();
    let mut expected = BURGER_LAYERS.to_vec();
    expected.extend(["counter", "diner"]);
    expected.sort();
    assert_eq!(apps, expected);
    for (name, app) in &config.app {
        assert_eq!(app.image.as_deref(), Some("burger:v1"), "{name}");
    }
    for layer in BURGER_LAYERS {
        let env = &config.app[*layer].env;
        assert_eq!(
            env.get("LAYER"),
            Some(&reliaburger::config::EnvValue::Plain(layer.to_string())),
            "{layer} must serve its own layer"
        );
        assert_eq!(
            env.get("VERSION"),
            Some(&reliaburger::config::EnvValue::Plain("v1".into()))
        );
    }
    let counter = &config.app["counter"];
    assert_eq!(
        counter
            .ingress
            .as_ref()
            .map(|ingress| ingress.host.as_str()),
        Some("burger.localhost")
    );
}

/// The tour changes one layer at a time with a small file each. Each must be
/// `burger.toml`'s app with exactly the change the tour describes, so a later
/// edit to `burger.toml` can't leave a step silently changing more.
#[test]
fn each_tour_change_file_changes_one_thing() {
    use reliaburger::config::{EnvValue, Replicas};
    let base = burger_config("burger.toml");
    let changes: [(&str, &str, &str, Option<u32>); 3] = [
        ("cheese-v2.toml", "cheese", "v2", None),
        ("patty-v3.toml", "patty", "v3", None),
        ("triple-patty.toml", "patty", "v1", Some(3)),
    ];
    for (file, app, version, replicas) in changes {
        let config = burger_config(file);
        let names: Vec<&String> = config.app.keys().collect();
        assert_eq!(names, [app], "{file} should change {app} alone");
        assert!(config.build.is_empty() && config.job.is_empty(), "{file}");
        let mut expected = base.app[app].clone();
        expected
            .env
            .insert("VERSION".into(), EnvValue::Plain(version.into()));
        if let Some(replicas) = replicas {
            expected.replicas = Replicas::Fixed(replicas);
        }
        assert_eq!(config.app[app], expected, "{file}");
        let page = read("docs/website/index.html");
        assert!(
            page.contains(&format!("relish apply burger/{file}")),
            "the tour doesn't apply {file}"
        );
    }
}

/// The tour's stateful step moves the till, an app of its own with a managed
/// volume, off its node with `relish drain --move-volumes` (#657). It must be
/// the burger image's till with a managed volume (no host path, which a drain
/// can't move, and no size, which needs root), behind its own ingress host,
/// and the tour must drain, uncordon and delete it.
#[test]
fn the_tour_moves_the_till_and_its_volume() {
    let config = burger_config("till.toml");
    let names: Vec<&String> = config.app.keys().collect();
    assert_eq!(names, ["till"], "till.toml should hold the till alone");
    assert!(config.build.is_empty() && config.job.is_empty());
    let till = &config.app["till"];
    assert_eq!(till.image.as_deref(), Some("burger:v1"));
    assert_eq!(till.args, ["till"]);
    assert_eq!(till.volumes.len(), 1);
    let volume = &till.volumes[0];
    assert_eq!(
        volume.path,
        Path::new("/data"),
        "the till's journal lives in /data"
    );
    assert!(volume.source.is_none(), "a host path can't move");
    assert!(volume.size.is_none(), "a sized volume needs root");
    assert_eq!(
        till.ingress.as_ref().map(|ingress| ingress.host.as_str()),
        Some("till.localhost")
    );
    assert!(!burger_config("burger.toml").app.contains_key("till"));
    let page = read("docs/website/index.html");
    for command in [
        "relish apply burger/till.toml",
        "curl http://till.localhost:18080",
        "NODE=$(curl -s http://till.localhost:18080/node)",
        "relish drain \"$NODE\" --move-volumes --no-wait",
        "relish drain status \"$NODE\"",
        "relish uncordon \"$NODE\"",
        "relish delete till",
    ] {
        assert!(
            page.contains(&format!("<code data-tour>{command}</code>")),
            "the tour doesn't run {command}"
        );
    }
}

/// Most tasks the tour's jobs step may submit. Fresh containers run at about
/// 12.7 jobs a second on the quickstart VM, so a handful keeps the step to a
/// few seconds of `relish batch watch` instead of most of the recording (#1015).
const TOUR_JOBS_MAX: i64 = 16;

/// Each cohort's `count` in the tour's job manifest, by cohort name.
fn burger_job_counts() -> std::collections::BTreeMap<String, i64> {
    // `toml::from_str`, not `.parse::<toml::Value>()`: since toml 0.9,
    // `Value`'s `FromStr` reads a single value, not a whole document.
    let manifest: toml::Table =
        toml::from_str(&read(&format!("{BURGER_SOURCE}/jobs.toml"))).unwrap();
    manifest["cohort"]
        .as_array()
        .unwrap()
        .iter()
        .map(|cohort| {
            let count = cohort["count"].as_integer().unwrap();
            let chunk = cohort["chunk_size"].as_integer().unwrap();
            assert!(
                (1..=count).contains(&chunk),
                "a chunk of {chunk} for {count} tasks"
            );
            (cohort["name"].as_str().unwrap().to_string(), count)
        })
        .collect()
}

/// The tour submits a few fast jobs in two resource profiles, and every place
/// that describes that step quotes the manifest's real counts.
#[test]
fn the_tour_jobs_step_is_short_and_quotes_the_manifest() {
    let counts = burger_job_counts();
    let names: Vec<&str> = counts.keys().map(String::as_str).collect();
    assert_eq!(
        names,
        ["large", "small"],
        "relish jobs should show two cohorts"
    );
    let (small, large) = (counts["small"], counts["large"]);
    let total = small + large;
    assert!(
        total <= TOUR_JOBS_MAX,
        "the tour submits {total} tasks; keep it to {TOUR_JOBS_MAX} or fewer"
    );

    let homepage = read("docs/website/index.html");
    let manual = read("docs/manual/08_five-minute-tour.md");
    let book = read("docs/book/17-a-million-jobs.md");
    let batch_manual = read("docs/manual/14_batch-jobs.md");
    let tour = read("scripts/demo/tour.sh");
    let quotes = [
        (
            "homepage",
            &homepage,
            format!("{small} small and {large} larger"),
        ),
        ("tour chapter", &manual, format!("asks for {total} tasks")),
        ("tour chapter", &manual, format!("{small} small ones")),
        ("tour chapter", &manual, format!("{large} larger ones")),
        ("book", &book, format!("{small} small and {large} larger")),
        (
            "batch chapter",
            &batch_manual,
            format!("{small} small tasks"),
        ),
        (
            "batch chapter",
            &batch_manual,
            format!("{large} large tasks"),
        ),
        ("tour.sh", &tour, format!("s[\"succeeded\"]=={total} ")),
        ("tour.sh", &tour, format!("All {total} tasks succeeded")),
    ];
    for (place, text, quote) in quotes {
        assert!(text.contains(&quote), "the {place} should say {quote:?}");
    }
    for (place, text) in [("homepage", &homepage), ("tour chapter", &manual)] {
        assert!(
            !text.to_lowercase().contains("thousand jobs"),
            "the {place} still promises a thousand jobs"
        );
    }
}

/// The workflow's `tar` line, run for real: unpacked, the tarball is a
/// `burger/` directory holding the example's files byte for byte, which is
/// what `curl … | tar xz` followed by `relish build burger/burger.toml` needs.
#[test]
fn the_packed_demo_app_unpacks_to_the_example_directory() {
    let scratch = tempfile::tempdir().unwrap();
    let tarball = scratch.path().join("burger.tar.gz");
    let arguments: Vec<String> = BURGER_PACK
        .split_whitespace()
        .skip(1)
        .map(|argument| {
            if argument == "docs/website/demo/burger.tar.gz" {
                tarball.display().to_string()
            } else {
                argument.to_string()
            }
        })
        .collect();
    let status = Command::new("tar")
        .args(&arguments)
        .current_dir(repository())
        // macOS's bsdtar would otherwise add `._*` resource-fork entries.
        .env("COPYFILE_DISABLE", "1")
        .status()
        .unwrap();
    assert!(status.success());

    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(
        std::fs::File::open(&tarball).unwrap(),
    ));
    let mut unpacked = Vec::new();
    for entry in archive.entries().unwrap() {
        let mut entry = entry.unwrap();
        let path = entry.path().unwrap().into_owned();
        assert!(
            path.starts_with("burger"),
            "{} is outside burger/",
            path.display()
        );
        if !entry.header().entry_type().is_file() {
            continue;
        }
        let name = path.file_name().unwrap().to_str().unwrap().to_string();
        let mut bytes = Vec::new();
        std::io::Read::read_to_end(&mut entry, &mut bytes).unwrap();
        let source = std::fs::read(repository().join(BURGER_SOURCE).join(&name)).unwrap();
        assert_eq!(bytes, source, "{name} differs from the example");
        unpacked.push(name);
    }
    unpacked.retain(|name| name != "burger");
    unpacked.sort();
    assert_eq!(unpacked, BURGER_FILES);
}

/// The README's quick start is a shortened tour: every `relish` line in it
/// must be one the tour runs (and so one the tests above parse), and it shows
/// the build step too.
#[test]
fn readme_quick_start_is_part_of_the_tour() {
    let readme = read("README.md");
    let start = readme
        .find(INSTALL_LINE)
        .expect("README lost the install line");
    let end = start + readme[start..].find("```").unwrap();
    let lines: Vec<String> = readme[start..end]
        .lines()
        .map(|line| line.split(" #").next().unwrap().trim().to_string())
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .collect();
    let tour = relish_lines(&homepage_commands());
    for line in relish_lines(&lines) {
        assert!(
            tour.contains(&line),
            "README runs {line:?}, which the tour doesn't"
        );
    }
    assert!(lines.iter().any(|line| line.contains(BURGER_URL)));
    assert!(lines.contains(&"relish build burger/burger.toml".to_string()));
}

/// Whitespace collapsed to single spaces, so where markup breaks a line
/// doesn't count.
fn normalise(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The README opens with the homepage's hero, word for word: the headline,
/// the agents line and the lede. Only the logo and the title come before it.
#[test]
fn readme_hero_matches_the_homepage() {
    let page = read("docs/website/index.html");
    let element = |open: &str, close: &str| {
        let start = page
            .find(open)
            .unwrap_or_else(|| panic!("index.html lost {open:?}"));
        let body = &page[start..];
        let body = &body[body.find('>').unwrap() + 1..];
        let body = &body[..body.find(close).unwrap()];
        decode(&strip_tags(&body.replace("<br>", " ")))
    };
    let homepage = normalise(
        &[
            element("<h1 id=\"title\"", "</h1>"),
            element("<p class=\"headline-agents\"", "</p>"),
            element("<p class=\"lede\"", "</p>"),
        ]
        .join(" "),
    );
    assert!(
        homepage.contains("built for AI agents to run"),
        "{homepage:?}"
    );

    let readme = read("README.md");
    let (start_marker, end_marker) = ("<!-- hero:start -->", "<!-- hero:end -->");
    let start = readme.find(start_marker).expect("README lost its hero") + start_marker.len();
    let end = readme.find(end_marker).expect("README's hero has no end");
    let hero = normalise(&readme[start..end].replace("**", ""));
    assert_eq!(
        hero, homepage,
        "the README's hero differs from index.html's"
    );
    assert_eq!(
        normalise(&strip_tags(&readme[..start - start_marker.len()])),
        "# Reliaburger",
        "only the logo and the title may come before the hero"
    );
}

/// The `id` of every `<section>` on the homepage, in page order.
fn section_ids(page: &str) -> Vec<Option<String>> {
    page.match_indices("<section")
        .map(|(start, _)| {
            let tag = &page[start..start + page[start..].find('>').unwrap()];
            tag.split(" id=\"")
                .nth(1)
                .map(|rest| rest[..rest.find('"').unwrap()].to_string())
        })
        .collect()
}

/// Every section has a stable `id` and its heading a `#` link to it, so a
/// section can be shared as `reliaburger.com/#install` (#280).
#[test]
fn every_section_can_be_linked_to() {
    let page = read("docs/website/index.html");
    let ids = section_ids(&page);
    assert!(
        ids.iter().all(Option::is_some),
        "a <section> has no id: {ids:?}"
    );
    let ids: Vec<String> = ids.into_iter().flatten().collect();
    let mut unique = ids.clone();
    unique.sort();
    unique.dedup();
    assert_eq!(unique.len(), ids.len(), "duplicate section ids: {ids:?}");
    for id in [
        "why",
        "install",
        "tour",
        "netboot",
        "debug",
        "act",
        "designed",
        "who",
        "start",
        "docs",
        "internals",
        "contributing",
    ] {
        assert!(ids.iter().any(|i| i == id), "no section with id {id:?}");
    }
    // The intro's heading is the page title; every other section's heading
    // carries a permalink.
    for id in ids.iter().filter(|id| *id != "intro") {
        assert!(
            page.contains(&format!("<a class=\"permalink\" href=\"#{id}\"")),
            "section {id:?} has no heading permalink"
        );
    }
    let css = read("docs/website/style.css");
    assert!(
        css.contains("scroll-margin-top"),
        "linked headings need scroll-margin-top"
    );
}

/// The page sets expectations before anyone installs, and, like the roadmap,
/// gives 1.0.0 the same target date as `docs/1.0.md`.
#[test]
fn the_status_box_says_who_it_is_for_and_when_1_0_0_is_due() {
    let page = read("docs/website/index.html");
    let start = page
        .find("<aside class=\"status status-note\"")
        .expect("the page has no status box");
    let install = page.find("<section id=\"install\"").unwrap();
    let after = page.find("<section id=\"scrutiny\"").unwrap();
    assert!(
        install < start && start < after,
        "the status box should sit straight after the install"
    );
    let text = strip_tags(&page[start..start + page[start..].find("</aside>").unwrap()]);
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    for phrase in ["home labs", "dev clusters", "production until 1.0.0"] {
        assert!(text.contains(phrase), "the status box lacks {phrase:?}");
    }
    // 1.0.0 is the only release with a target date (maintainer decision,
    // 31 December 2026). When it moves, every page moves with it.
    const TARGET: &str = "end of February 2027";
    for document in [
        text.clone(),
        read("docs/website/features.html"),
        read("docs/1.0.md"),
        read("docs/roadmap.md"),
    ] {
        let document = document.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(document.contains(TARGET), "a page lacks the 1.0.0 target");
        assert!(!document.contains("no date yet"));
    }
    assert!(!page.contains("January 2027"));
}

/// The day run is the page's headline claim, so its memory chart stays beside
/// it through later releases, in its own directory because a promotion empties
/// `assets/soak/`. It's a copy of the record's chart, shown lazily like the rest.
#[test]
fn the_jobs_section_shows_the_day_run_s_memory_chart_from_its_record() {
    let page = read("docs/website/index.html");
    let start = page.find("<section id=\"job-throughput\"").unwrap();
    let section = &page[start..start + page[start..].find("</section>").unwrap()];
    let source = "assets/day-run/rss.svg";
    let tag = img_tags(section)
        .into_iter()
        .find(|tag| attribute(tag, "src") == Some(source))
        .expect("the jobs section doesn't show the day run's memory chart");
    assert!(attribute(tag, "alt").is_some_and(|alt| !alt.trim().is_empty()));
    assert_eq!(attribute(tag, "loading"), Some("lazy"));
    for size in ["width", "height"] {
        assert!(attribute(tag, size).is_some(), "the chart has no {size}");
    }
    assert_eq!(
        read("docs/website/assets/day-run/rss.svg"),
        read(&format!(
            "docs/qualification/{DAY_RUN_RECORD}-charts/rss.svg"
        )),
        "the day run's chart differs from its record; copy it again"
    );
    assert!(
        section.contains(&format!("docs/qualification/{DAY_RUN_RECORD}.md")),
        "the jobs section doesn't link the day run's record"
    );
}

/// The newest whole day of jobs the page leads with: the published 0.3.5's
/// 24-hour run on the Mac Studio (maintainer decision, 6 December 2026).
const DAY_RUN_RECORD: &str = "2026-12-05-v0.3.5-day-run";

/// How many tasks that day accepted, as the page quotes it.
const DAY_RUN_COUNT: &str = "2,357,254,429";

/// The worked examples are the next step after the tour, so the homepage
/// links them from the masthead, the release note that announced them and the
/// tour's end (maintainer decision, 6 December 2026).
#[test]
fn the_homepage_links_the_worked_examples_from_the_nav_the_release_note_and_the_tour() {
    let page = read("docs/website/index.html");
    let examples = "href=\"./examples/\"";

    let start = page.find("<nav aria-label=\"Main navigation\">").unwrap();
    let nav = &page[start..start + page[start..].find("</nav>").unwrap()];
    let labels: Vec<String> = nav
        .split("<a ")
        .skip(1)
        .map(|link| {
            let text = &link[link.find('>').unwrap() + 1..link.find("</a>").unwrap()];
            decode(&strip_tags(text))
                .replace('↗', "")
                .trim()
                .to_string()
        })
        .collect();
    assert_eq!(
        labels,
        [
            "Agents",
            "Tour",
            "Install",
            "Examples",
            "Docs",
            "What’s ready?",
            "GitHub"
        ],
        "the masthead's links, in order"
    );
    assert!(nav.contains(&format!("{examples}>Examples</a>")));

    let note = blocks_containing(&page, "gallery of");
    assert!(
        note.iter()
            .any(|block| block.contains(&format!("{examples}>worked examples</a>"))),
        "the release note's \"gallery of worked examples\" should link the gallery"
    );

    let start = page.find("<section id=\"tour\"").unwrap();
    let tour = &page[start..start + page[start..].find("</section>").unwrap()];
    assert!(
        tour.contains(examples),
        "the tour should end by pointing at the worked examples"
    );
}

/// The page a new cluster serves tells people what to type next, so every
/// command on it has to parse.
#[test]
fn every_command_on_the_welcome_page_parses_with_the_real_cli() {
    let page = read("src/relish/quickstart/welcome.html");
    let mut commands = Vec::new();
    for block in page.split("<code>").skip(1) {
        let block = decode(&strip_tags(&block[..block.find("</code>").unwrap()]));
        commands.extend(block.lines().map(str::to_string));
    }
    let relish = relish_lines(&commands);
    assert!(relish.len() >= 6, "too few commands found: {relish:?}");
    for command in relish {
        parses(&command).unwrap_or_else(|error| panic!("{command:?}: {error}"));
    }
}

/// The page leads with the prompt for an agent: the first thing to copy is the
/// line that sends it to the playbook on `/agents`, in the hero. The one-line
/// install is still on the page, in the install section the hero links, and
/// building from source stays the last path (#280).
#[test]
fn the_page_leads_with_the_agent_prompt_and_keeps_the_one_line_install() {
    let page = read("docs/website/index.html");
    let first_snippet = &page[page.find("<pre").unwrap()..];
    let first_snippet = &first_snippet[..first_snippet.find("</pre>").unwrap()];
    assert_eq!(decode(&strip_tags(first_snippet)), AGENT_PROMPT);
    let intro = &page[page.find("<section id=\"intro\"").unwrap()..];
    let intro = &intro[..intro.find("</section>").unwrap()];
    assert!(
        intro.contains(first_snippet),
        "the prompt is in the hero, not below it"
    );
    assert!(
        intro.contains("<a href=\"#install\">Or install it yourself"),
        "the hero links the install section"
    );
    let install = &page[page.find("<section id=\"install\"").unwrap()..];
    let install = &install[..install.find("</section>").unwrap()];
    assert!(
        marked_commands(install, "data-agent-prompt") == [AGENT_PROMPT],
        "the install section's prompt is the hero's"
    );
    assert!(
        decode(&strip_tags(install)).contains(INSTALL_LINE),
        "the install section lost the one-line install"
    );
    let ids: Vec<String> = section_ids(&page).into_iter().flatten().collect();
    let position = |id: &str| ids.iter().position(|i| i == id).unwrap();
    assert!(position("install") < position("start"));
    for stale in [
        "Arrives with 0.1.0",
        "Working towards 0.1.0",
        "release-not-published",
    ] {
        assert!(!page.contains(stale), "the page still says {stale:?}");
    }
}

/// The version the bootstrap installs by default is the one the site, the
/// READMEs and the tour chapter announce, so promoting a release can't flip
/// one of them and forget the rest (#317).
#[test]
fn the_site_and_docs_announce_the_version_the_installer_installs() {
    let installer = read("docs/website/install.sh");
    let default = installer
        .split("${RELIABURGER_VERSION:-")
        .nth(1)
        .and_then(|rest| rest.split('}').next())
        .expect("install.sh has no RELIABURGER_VERSION default");
    let version = default.trim_start_matches('v');
    let notes = format!("https://github.com/reliaburger/reliaburger/releases/tag/{default}");

    let page = read("docs/website/index.html");
    for expected in [
        format!("APACHE 2.0 · {version}<"),
        format!("<strong>{version}: "),
        format!("href=\"{notes}\""),
    ] {
        assert!(page.contains(&expected), "index.html lacks {expected:?}");
    }
    assert_eq!(
        page.matches("/releases/tag/").count(),
        page.matches(&notes).count(),
        "index.html links release notes other than {notes}"
    );
    for (path, expected) in [
        ("README.md", format!("{version} was released on")),
        ("docs/README.md", notes.clone()),
        ("docs/quickstart.md", format!("signed {version} release")),
        (
            "docs/manual/08_five-minute-tour.md",
            format!("signed {version} release"),
        ),
        ("docs/linux-servers.md", format!("VERSION=\"{default}\"")),
        ("docs/releasing.md", format!("(`{default}` today)")),
    ] {
        assert!(read(path).contains(&expected), "{path} lacks {expected:?}");
    }
}

/// A comparison page may say it describes the release the public installer
/// installs only while that's true. They were written against 0.2.2 and
/// still said so when the installer had moved six releases on (#2496).
#[test]
fn comparison_pages_only_claim_the_installed_release_when_they_describe_it() {
    let default = installer_default();
    let installed = versions_named(default.trim_start_matches('v'));
    let directory = repository().join("docs/website/compare");
    let mut pages: Vec<PathBuf> = std::fs::read_dir(&directory)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension == "html")
        })
        .collect();
    pages.sort();
    assert!(!pages.is_empty(), "no comparison pages found");
    let mut wrong = Vec::new();
    for page in pages {
        let text = decode(&strip_tags(&std::fs::read_to_string(&page).unwrap()));
        let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
        // A full stop ends a sentence only before a space: "0.2.2" stays whole.
        for sentence in text.split(". ") {
            if !(sentence.contains("installer installs") || sentence.contains("installs released"))
            {
                continue;
            }
            let named = versions_named(sentence);
            if named.is_empty() || named.iter().any(|version| installed[..] != [*version]) {
                wrong.push(format!(
                    "{}: {sentence:?}",
                    page.file_name().unwrap().to_string_lossy()
                ));
            }
        }
    }
    assert!(
        wrong.is_empty(),
        "these sentences say the installer ({default}) installs another release:\n{}",
        wrong.join("\n")
    );
}

// --- Stale pages fail the suite (#2552) --------------------------------------

/// Every comparison page under `docs/website/compare/`, sorted.
fn comparison_pages() -> Vec<PathBuf> {
    let directory = repository().join("docs/website/compare");
    let mut pages: Vec<PathBuf> = std::fs::read_dir(&directory)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension == "html")
        })
        .collect();
    pages.sort();
    assert!(!pages.is_empty(), "no comparison pages found");
    pages
}

/// The release a comparison page says it was last checked against, from its
/// one visible "Checked against Reliaburger X.Y.Z" line.
fn checked_against(page: &str) -> Result<(u64, u64, u64), String> {
    const LINE: &str = "checked against reliaburger ";
    let text = decode(&strip_tags(page)).to_lowercase();
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let found: Vec<&str> = text
        .match_indices(LINE)
        .map(|(at, _)| &text[at + LINE.len()..])
        .collect();
    match found.as_slice() {
        [rest] => versions_named(rest.split(' ').next().unwrap_or(""))
            .first()
            .copied()
            .ok_or_else(|| "its \"Checked against Reliaburger\" line names no version".to_string()),
        [] => Err("it has no \"Checked against Reliaburger X.Y.Z\" line".into()),
        _ => Err(format!(
            "it has {} \"Checked against Reliaburger\" lines",
            found.len()
        )),
    }
}

/// Every Reliaburger release a page links or pins: a `/releases/tag/`,
/// `/releases/download/`, `/tree/` or `/blob/` link to one of our tags, and a
/// `RELIABURGER_VERSION=` install pin.
fn tagged_versions(page: &str) -> Vec<String> {
    let mut found = Vec::new();
    for prefix in [
        "github.com/reliaburger/reliaburger/releases/tag/v",
        "github.com/reliaburger/reliaburger/releases/download/v",
        "github.com/reliaburger/reliaburger/tree/v",
        "github.com/reliaburger/reliaburger/blob/v",
        "RELIABURGER_VERSION=v",
    ] {
        for (at, _) in page.match_indices(prefix) {
            let rest = &page[at + prefix.len()..];
            let end = rest
                .find(|c: char| !(c.is_ascii_digit() || c == '.'))
                .unwrap_or(rest.len());
            found.push(rest[..end].trim_end_matches('.').to_string());
        }
    }
    found
}

/// More than one minor version behind: 0.2.x against 0.3.y is fine, 0.2.x
/// against 0.4.0 isn't, and so is anything from an older major.
fn more_than_one_minor_behind(checked: (u64, u64, u64), installed: (u64, u64, u64)) -> bool {
    checked.0 < installed.0 || (checked.0 == installed.0 && checked.1 + 1 < installed.1)
}

#[test]
fn a_release_more_than_one_minor_behind_is_stale() {
    assert!(!more_than_one_minor_behind((0, 3, 5), (0, 3, 5)));
    assert!(!more_than_one_minor_behind((0, 2, 2), (0, 3, 5)));
    assert!(more_than_one_minor_behind((0, 2, 2), (0, 4, 0)));
    assert!(more_than_one_minor_behind((0, 9, 0), (1, 0, 0)));
}

#[test]
fn a_comparison_page_states_the_release_it_was_checked_against_once() {
    assert_eq!(
        checked_against("<p>Checked against <b>Reliaburger</b>\n 0.2.2.</p>"),
        Ok((0, 2, 2))
    );
    assert!(checked_against("<p>Reliaburger 0.2.2</p>").is_err());
    assert!(
        checked_against("Checked against Reliaburger 0.2.2. Checked against Reliaburger 0.3.0")
            .is_err()
    );
}

#[test]
fn tagged_links_and_install_pins_are_read_but_other_projects_tags_are_not() {
    let page = r#"<a href="https://github.com/reliaburger/reliaburger/blob/v0.2.2/README.md">x</a>
        <a href="https://github.com/reliaburger/reliaburger/releases/tag/v0.3.0">0.3.0</a>.
        <code>RELIABURGER_VERSION=v0.2.2 sh</code>
        <a href="https://github.com/hashicorp/nomad/releases/tag/v2.0.7">nomad</a>
        <a href="https://github.com/reliaburger/reliaburger/blob/main/CHANGELOG.md">log</a>"#;
    assert_eq!(tagged_versions(page), ["0.3.0", "0.2.2", "0.2.2"]);
}

/// Each comparison page says which release it was last checked against, and
/// that release is at most one minor version behind the one the installer
/// installs (maintainer decision, 28 November 2026: re-checking every page
/// at every release costs too much). Its links to tagged sources and its
/// install pins name that same release, so a reader who follows them reads
/// what the page describes (#2552).
#[test]
fn comparison_pages_were_checked_against_a_release_at_most_one_minor_behind() {
    let default = installer_default();
    let installed = versions_named(default.trim_start_matches('v'))[0];
    let mut wrong = Vec::new();
    for path in comparison_pages() {
        let name = path.file_name().unwrap().to_string_lossy().to_string();
        let page = std::fs::read_to_string(&path).unwrap();
        let checked = match checked_against(&page) {
            Ok(checked) => checked,
            Err(problem) => {
                wrong.push(format!("{name}: {problem}"));
                continue;
            }
        };
        let stated = format!("{}.{}.{}", checked.0, checked.1, checked.2);
        if more_than_one_minor_behind(checked, installed) {
            wrong.push(format!(
                "{name}: checked against {stated}, more than one minor behind {default}; re-check it"
            ));
        }
        for linked in tagged_versions(&page) {
            if linked != stated {
                wrong.push(format!(
                    "{name}: links or pins {linked}, but says it was checked against {stated}"
                ));
            }
        }
    }
    assert!(
        wrong.is_empty(),
        "stale comparison pages:\n{}",
        wrong.join("\n")
    );
}

/// The whitepaper's version line names the release the installer installs,
/// so the paper doesn't present an old release as the current design (#2552).
#[test]
fn the_whitepaper_names_the_installed_release() {
    let default = installer_default();
    let version = default.trim_start_matches('v');
    let paper = read("docs/whitepaper.md");
    let line = paper
        .lines()
        .find(|line| line.starts_with("**Version "))
        .expect("docs/whitepaper.md has no **Version …** line");
    assert!(
        line.starts_with(&format!("**Version {version}, ")),
        "the whitepaper says {line:?}; the installer installs {version}"
    );
}

// --- End of the stale-page tests (#2552) ---------------------------------------

/// Every command snippet gets a copy button from the page's script, so
/// without JavaScript there's no dead button, just selectable text (#280).
#[test]
fn command_snippets_are_copyable_and_still_selectable_without_script() {
    let page = read("docs/website/index.html");
    assert!(page.contains("<script src=\"./assets/copy.js\" defer></script>"));
    assert!(
        !page.contains("class=\"copy\""),
        "copy buttons come from the script, not the markup"
    );
    let script = read("docs/website/assets/copy.js");
    assert!(script.contains("querySelectorAll(\"pre\")"));
    assert!(script.contains("aria-live"));
    assert!(script.contains("\"Copied\""));
    let css = read("docs/website/style.css");
    assert!(!css.contains("user-select: none"));
}

/// Every innermost rule in a stylesheet, as `(selector, declarations)`.
/// An `@media` block's own braces are skipped; the rules inside it count.
fn css_rules(css: &str) -> Vec<(String, String)> {
    let mut rules = Vec::new();
    let mut selector_start = 0;
    let mut open: Option<(String, usize)> = None;
    for (index, character) in css.char_indices() {
        match character {
            '{' => {
                open = Some((css[selector_start..index].trim().to_string(), index + 1));
                selector_start = index + 1;
            }
            '}' => {
                if let Some((selector, body_start)) = open.take() {
                    rules.push((selector, css[body_start..index].to_string()));
                }
                selector_start = index + 1;
            }
            _ => {}
        }
    }
    rules
}

/// A box the site paints dark sets its own text colour, so nothing inside it
/// inherits the page's dark ink. `.tour .copyable` once painted the wrapper
/// that `copy.js` puts round every `<pre>` without one, and the commands under
/// "Test your agent on your own cluster first", "Guardrails you write once"
/// and "Ask the cluster why" showed as empty black boxes.
#[test]
fn every_dark_box_on_the_site_sets_its_own_text_colour() {
    let dark = ["var(--ink)", "#303c32"];
    for sheet in ["docs/website/style.css", "docs/website/comparisons.css"] {
        let css = read(sheet);
        let mut checked = 0;
        for (selector, body) in css_rules(&css) {
            let declarations: Vec<&str> = body.split(';').map(str::trim).collect();
            let paints_dark = declarations.iter().any(|declaration| {
                declaration
                    .strip_prefix("background:")
                    .is_some_and(|value| dark.contains(&value.trim()))
            });
            if !paints_dark {
                continue;
            }
            checked += 1;
            assert!(
                declarations.iter().any(|d| d.starts_with("color:")),
                "{sheet}: `{selector}` paints a dark background but sets no `color`, \
                 so its text inherits the page's dark ink"
            );
        }
        if sheet.ends_with("style.css") {
            assert!(checked > 5, "found only {checked} dark rules in {sheet}");
        }
    }
}

/// Every release carries the PDFs, so the page links the stable "latest"
/// release assets rather than sending people to CI artefacts (#280).
#[test]
fn the_pdfs_come_from_the_latest_release() {
    let page = read("docs/website/index.html");
    for pdf in [
        "reliaburger-whitepaper.pdf",
        "building-reliaburger.pdf",
        "reliaburger-design-docs.pdf",
        "reliaburger-roadmap.pdf",
    ] {
        let url =
            format!("https://github.com/reliaburger/reliaburger/releases/latest/download/{pdf}");
        assert!(page.contains(&url), "no link to {url}");
    }
    assert!(
        !page.contains("<strong>Artifacts</strong>"),
        "the page still sends people to CI artefacts for the PDFs"
    );
}

/// The byte ranges of every `<details>…</details>` element on the page. The
/// page doesn't nest them, which the assertion below keeps true.
fn details_ranges(page: &str) -> Vec<std::ops::Range<usize>> {
    let opens: Vec<usize> = page.match_indices("<details").map(|(at, _)| at).collect();
    let closes: Vec<usize> = page
        .match_indices("</details>")
        .map(|(at, tag)| at + tag.len())
        .collect();
    assert_eq!(opens.len(), closes.len(), "unbalanced <details>");
    let ranges: Vec<_> = opens.into_iter().zip(closes).map(|(o, c)| o..c).collect();
    for range in &ranges {
        assert!(range.start < range.end, "<details> closes before it opens");
    }
    for pair in ranges.windows(2) {
        assert!(pair[0].end <= pair[1].start, "nested <details>");
    }
    ranges
}

/// People didn't notice the tour while the whole section sat in one collapsed
/// `<details>`. The heading and the recording stay in plain view, loaded
/// without a click; only the command list folds away.
#[test]
fn the_tour_recording_is_always_visible_and_only_the_commands_fold() {
    let page = read("docs/website/index.html");
    let folded = details_ranges(&page);
    let inside = |at: usize| folded.iter().any(|range| range.contains(&at));

    for marker in [
        "<section id=\"tour\"",
        "id=\"tour-title\"",
        "id=\"tour-recording\"",
    ] {
        let at = page.find(marker).unwrap_or_else(|| panic!("no {marker}"));
        assert!(!inside(at), "{marker} is inside a <details>");
    }

    let commands = page
        .find("<details class=\"tour-commands\" id=\"tour-commands\">")
        .expect("the tour's commands aren't in their own <details>");
    let rest = &page[commands..];
    let summary = &rest[rest.find("<summary>").unwrap()..rest.find("</summary>").unwrap()];
    assert!(
        strip_tags(summary).starts_with("Show the commands"),
        "the commands' summary reads {summary:?}"
    );
    let fold = folded.iter().find(|range| range.start == commands).unwrap();
    assert!(fold.start > page.find("id=\"tour-recording\"").unwrap());
    let steps = page.find("<ol class=\"tour-steps\">").unwrap();
    assert!(fold.contains(&steps), "the tour's steps aren't folded");
    // Every tour command is in the fold, bar the pointer to the CLI's own copy.
    for (at, _) in page.match_indices("<code data-tour>") {
        let command = &page[at..at + page[at..].find("</code>").unwrap()];
        if strip_tags(command) == "relish manual tour" {
            continue;
        }
        assert!(fold.contains(&at), "{command:?} is outside the fold");
    }

    // The recording loads by itself, not when something is opened.
    let player = read("docs/website/assets/tour-player.js");
    assert!(player.contains("IntersectionObserver"));
    assert!(
        !player.contains("\"toggle\""),
        "the player still waits for a toggle"
    );
    assert!(!player.contains("closest(\"details\")"));
}

/// Each tour step is a three-column grid: the step number, one command block,
/// one paragraph (`.tour-steps li` in `style.css`). A second paragraph wraps
/// onto a new row and lands in the 2.5rem number column, one word per line,
/// as step 06 did after its batch-jobs note was added (8 October 2026).
#[test]
fn every_tour_step_is_one_command_block_then_one_paragraph() {
    let page = read("docs/website/index.html");
    let start = page.find("<ol class=\"tour-steps\">").unwrap();
    let list = &page[start..start + page[start..].find("</ol>").unwrap()];
    for (number, step) in list.split("<li>").skip(1).enumerate() {
        let step = &step[..step.find("</li>").expect("unterminated tour step")];
        let label = format!("tour step {:02}", number + 1);
        assert_eq!(
            step.matches("<p>").count(),
            1,
            "{label} needs exactly one paragraph"
        );
        assert!(
            step.matches("<pre>").count() <= 1,
            "{label} has more than one command block"
        );
        if let Some(pre) = step.find("<pre>") {
            assert!(
                pre < step.find("<p>").unwrap(),
                "{label}'s paragraph comes before its commands"
            );
        }
    }
}

// --- What the installed release has (#688) ---------------------------------

const RELEASED_CLI: &str = "scripts/release/released-cli.tsv";

/// The tag `install.sh` fetches by default, such as `v0.2.0`.
fn installer_default() -> String {
    read("docs/website/install.sh")
        .split("${RELIABURGER_VERSION:-")
        .nth(1)
        .and_then(|rest| rest.split('}').next())
        .expect("install.sh has no RELIABURGER_VERSION default")
        .to_string()
}

pub(crate) fn released_cli() -> reliaburger::relish::released_cli::ReleasedCli {
    reliaburger::relish::released_cli::ReleasedCli::parse(&read(RELEASED_CLI)).unwrap()
}

/// What docs write next to a command the installed release lacks, e.g.
/// `0.2.0, not in 0.1.6`: this build's version against the installer's.
fn unreleased_label() -> String {
    let upcoming = env!("CARGO_PKG_VERSION").split('-').next().unwrap();
    released_cli().unreleased_label(upcoming)
}

/// The manual's reference chapter with its generated command list cut out,
/// and that list.
fn reference_split() -> (String, String) {
    use reliaburger::relish::command_reference::{END_MARKER, REFERENCE_CHAPTER, START_MARKER};
    let reference = read(REFERENCE_CHAPTER);
    let start = reference.find(START_MARKER).unwrap();
    let end = reference.find(END_MARKER).unwrap();
    (
        format!("{}{}", &reference[..start], &reference[end..]),
        reference[start..end].to_string(),
    )
}

/// The `relish …` commands in one Markdown block: every line of a fenced
/// block, or every inline code span of a paragraph.
fn block_commands(block: &str) -> Vec<String> {
    if block.trim_start().starts_with("```") {
        return block
            .lines()
            .map(|line| line.split(" #").next().unwrap().trim().to_string())
            .filter(|line| line.starts_with("relish "))
            .collect();
    }
    block
        .split('`')
        .skip(1)
        .step_by(2)
        .filter(|span| span.starts_with("relish "))
        .map(str::to_string)
        .collect()
}

/// Every `relish …` mention in a Markdown document, each with its paragraph
/// (or its fenced block) as the context a version label has to be in.
fn markdown_mentions(document: &str) -> Vec<(String, String)> {
    let mut blocks = Vec::new();
    let mut block = String::new();
    let mut in_fence = false;
    for line in document.lines() {
        let fence = line.trim_start().starts_with("```");
        if fence && !in_fence {
            blocks.push(std::mem::take(&mut block));
        }
        if !in_fence && !fence && line.trim().is_empty() {
            blocks.push(std::mem::take(&mut block));
            continue;
        }
        block.push_str(line);
        block.push('\n');
        if fence && in_fence {
            blocks.push(std::mem::take(&mut block));
        }
        if fence {
            in_fence = !in_fence;
        }
    }
    blocks.push(block);
    blocks
        .iter()
        .flat_map(|block| {
            block_commands(block)
                .into_iter()
                .map(|command| (command, block.clone()))
        })
        .collect()
}

/// Every `relish …` line inside a `<code>` element on the homepage that isn't
/// a tour step, with the innermost `<details>` (or else `<section>`) around it.
fn homepage_mentions() -> Vec<(String, String)> {
    let page = read("docs/website/index.html");
    let enclosing = |at: usize, open: &str, close: &str| -> Option<String> {
        let start = page[..at].rfind(open)?;
        if page[start..at].contains(close) {
            return None;
        }
        let end = at + page[at..].find(close)? + close.len();
        Some(page[start..end].to_string())
    };
    let mut mentions = Vec::new();
    for (at, _) in page.match_indices("<code") {
        let tag_end = at + page[at..].find('>').unwrap();
        if page[at..tag_end].contains("data-tour") {
            continue;
        }
        let end = tag_end + page[tag_end..].find("</code>").unwrap();
        let text = decode(&strip_tags(&page[tag_end + 1..end]));
        for line in text.lines().map(str::trim) {
            if !line.starts_with("relish ") {
                continue;
            }
            let context = enclosing(at, "<details", "</details>")
                .or_else(|| enclosing(at, "<section", "</section>"))
                .unwrap_or_default();
            mentions.push((line.to_string(), decode(&strip_tags(&context))));
        }
    }
    mentions
}

/// A visitor installs the release `install.sh` names, so every command the
/// site, the README, the tour and the manual's command list offer must exist
/// in it, or say which release adds it. The tour itself may only use
/// released commands.
#[test]
fn every_advertised_command_exists_in_the_installed_release() {
    let released = released_cli();
    let installer = installer_default();
    assert_eq!(
        released.version(),
        installer,
        "{RELEASED_CLI} describes {} but install.sh installs {installer}; regenerate it with \
         `python3 scripts/release/released_cli.py {installer} > {RELEASED_CLI}`",
        released.version()
    );
    let label = unreleased_label();
    let mut failures = Vec::new();

    use reliaburger::relish::command_reference::{REFERENCE_CHAPTER, REGENERATE_COMMAND};
    let readme = read("README.md");
    let (reference, generated) = reference_split();
    let start = readme.find(INSTALL_LINE).unwrap();
    let end = start + readme[start..].find("```").unwrap();
    let quick_start: Vec<String> = readme[start..end]
        .lines()
        .map(|line| line.split(" #").next().unwrap().trim().to_string())
        .collect();
    let mut tour = relish_lines(&homepage_commands());
    tour.extend(relish_lines(&manual_commands()));
    tour.extend(relish_lines(&quick_start));
    for command in &tour {
        if let Err(rejection) = released.check(command) {
            failures.push(format!("the tour runs `{command}`: {rejection}"));
        }
    }

    let mut entries = 0;
    for line in generated.lines() {
        let Some(synopsis) = line.trim_start().strip_prefix("- `") else {
            continue;
        };
        let synopsis = &synopsis[..synopsis.find('`').unwrap()];
        entries += 1;
        let labelled = line.contains(&format!("*({label})*"));
        match (released.check(synopsis), labelled) {
            (Ok(()), false) | (Err(_), true) => {}
            (Ok(()), true) => failures.push(format!(
                "{REFERENCE_CHAPTER} labels `{synopsis}` ({label}), but {installer} has it"
            )),
            (Err(rejection), false) => failures.push(format!(
                "{REFERENCE_CHAPTER} lists `{synopsis}` unlabelled: {rejection}; run `{REGENERATE_COMMAND}`"
            )),
        }
    }
    assert!(
        entries > 50,
        "found only {entries} command entries in {REFERENCE_CHAPTER}"
    );

    let mut mentions = markdown_mentions(&readme);
    mentions.extend(markdown_mentions(&reference));
    mentions.extend(markdown_mentions(&read(
        "docs/manual/08_five-minute-tour.md",
    )));
    mentions.extend(homepage_mentions());
    assert!(mentions.len() > 20, "found only {mentions:?}");

    // Once a release is installed, labels naming the one before it are stale.
    let installed = installer.trim_start_matches('v');
    let stale = regex::Regex::new(r"(\d+\.\d+\.\d+), not in (\d+\.\d+\.\d+)").unwrap();
    for path in [
        "README.md",
        "docs/README.md",
        "docs/website/index.html",
        "docs/manual/08_five-minute-tour.md",
        "docs/manual/14_batch-jobs.md",
        REFERENCE_CHAPTER,
    ] {
        for found in stale.captures_iter(&read(path)) {
            if &found[2] != installed || &found[1] == installed {
                failures.push(format!(
                    "{path} says \"{}\", but install.sh installs {installed}",
                    &found[0]
                ));
            }
        }
    }
    for (command, context) in &mentions {
        if let Err(rejection) = released.check(command)
            && !context.contains(&label)
        {
            failures.push(format!(
                "`{command}` is offered without \"{label}\" beside it: {rejection}"
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// The version in a cast's header title, `Reliaburger 0.1.4: …`.
fn recorded_version(cast: &str) -> String {
    let header: serde_json::Value =
        serde_json::from_str(read(cast).lines().next().unwrap()).unwrap();
    let title = header["title"].as_str().expect("the cast has no title");
    title
        .strip_prefix("Reliaburger ")
        .and_then(|rest| rest.split(':').next())
        .filter(|version| version.split('.').count() == 3)
        .unwrap_or_else(|| panic!("{cast}'s title {title:?} names no version"))
        .to_string()
}

/// `scripts/demo/tour.sh --record … --install vX.Y.Z` writes the version
/// into the cast's title, the page's caption names it, and it's the one the
/// installer fetches, so a promotion can't forget the re-record (#688).
#[test]
fn the_tour_recording_matches_the_installer_version() {
    let recorded = recorded_version("docs/website/assets/tour.cast");
    let page = read("docs/website/index.html");
    assert!(
        page.contains(&format!("against the published {recorded} install")),
        "the tour's caption doesn't say it was recorded against {recorded}"
    );
    assert!(
        read("scripts/demo/tour.sh").contains("--title \"Reliaburger ${TITLE_VERSION}:"),
        "tour.sh no longer writes the version into the cast's title"
    );
    let installer = installer_default();
    assert_eq!(
        format!("v{recorded}"),
        installer,
        "the tour was recorded against {recorded}, but install.sh installs {installer}; \
         re-record it (docs/website/README.md, \"Re-recording the tour\")"
    );
}

/// Each release in the roadmap's list with the name it gives it
/// (`- [ ] **0.3.0: "Bare metal in an hour"**`), lower-cased.
fn roadmap_release_names() -> Vec<(String, String)> {
    let mut names = Vec::new();
    for line in read("docs/roadmap.md").lines() {
        let Some(heading) = line
            .strip_prefix("- [x] **")
            .or_else(|| line.strip_prefix("- [ ] **"))
        else {
            continue;
        };
        let Some((versions, rest)) = heading.split_once(": ") else {
            continue;
        };
        let name = match rest.strip_prefix('"') {
            Some(quoted) => quoted.split('"').next().unwrap(),
            None => rest.split(['.', '*']).next().unwrap(),
        };
        for version in versions.split(" and ") {
            names.push((version.to_string(), name.trim().to_lowercase()));
        }
    }
    names
}

/// The landing page's release cards use the roadmap's names and link to
/// something real (D37): no "MVP", no "MDE", no arrow that goes nowhere.
#[test]
fn release_cards_use_roadmap_release_names() {
    let page = read("docs/website/index.html");
    let roadmap = roadmap_release_names();
    let mut cards = Vec::new();
    for (at, _) in page.match_indices("<aside class=\"status\"") {
        let card = &page[at..at + page[at..].find("</aside>").unwrap()];
        let strong = &card[card.find("<strong>").unwrap() + "<strong>".len()..];
        let strong = decode(&strong[..strong.find("</strong>").unwrap()]);
        let (version, name) = strong
            .split_once(": ")
            .unwrap_or_else(|| panic!("card {strong:?} isn't \"VERSION: name\""));
        assert!(
            roadmap
                .iter()
                .any(|(v, n)| v == version && *n == name.to_lowercase()),
            "card {strong:?} doesn't match a release heading in docs/roadmap.md"
        );
        assert!(
            card.contains("<a href=\"https://"),
            "card {strong:?} links nowhere"
        );
        assert_eq!(
            card.matches('↗').count(),
            card.matches("<span aria-hidden=\"true\">↗</span></a>")
                .count(),
            "card {strong:?} has an arrow outside a link"
        );
        cards.push(version.to_string());
    }
    // The installed release's card, wherever the installer's default points.
    let installed = installer_default();
    for release in [installed.trim_start_matches('v'), "0.4.3", "0.4.4"] {
        assert!(
            cards.iter().any(|card| card == release),
            "no {release} card"
        );
    }
    for stale in ["(MVP)", "(MDE)", "0.7.0"] {
        assert!(!page.contains(stale), "the page still says {stale:?}");
    }
}

/// Every recording under `assets/` is one the page plays, and every one it
/// plays is there: an orphaned cast is a stale demo nobody checks.
#[test]
fn the_site_references_every_published_cast() {
    let page = read("docs/website/index.html");
    let mut on_disk: Vec<String> = std::fs::read_dir(repository().join("docs/website/assets"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| name.ends_with(".cast"))
        .collect();
    on_disk.sort();
    let mut played: Vec<String> = page
        .split("data-cast=\"./assets/")
        .skip(1)
        .map(|rest| rest[..rest.find('"').unwrap()].to_string())
        .collect();
    played.sort();
    assert_eq!(on_disk, played);
}

/// The line the Pages workflow uses to find the release the installer
/// fetches, and the ones that take the demo's files from that release.
const DEMO_TAG_LINE: &str =
    "tag=$(sed -n 's/.*RELIABURGER_VERSION:-\\(v[0-9][0-9.]*\\)}.*/\\1/p' docs/website/install.sh)";
const DEMO_FETCH_LINE: &str = "git fetch --depth=1 origin \"refs/tags/$tag:refs/tags/$tag\"";
const DEMO_CHECKOUT_LINE: &str =
    "git checkout \"$tag\" -- examples/kubernetes/podinfo.yaml examples/demo/burger";

/// `/demo/*` is what someone who just installed the release runs, so the
/// workflow publishes it from that release's tag, not from `main` (#688).
/// GitHub lists an uploaded Pages artifact a moment after the upload
/// finishes, and Pages now and then refuses a deploy it takes on a retry. A
/// deploy straight after the upload failed three times in December 2026, so
/// the workflow waits first and retries once.
#[test]
fn the_pages_deploy_waits_for_the_artifact_and_retries_once() {
    let workflow = read(".github/workflows/static.yml");
    let upload = workflow
        .find("actions/upload-pages-artifact@")
        .expect("no Pages upload");
    let wait = workflow
        .find("run: sleep 15")
        .expect("no wait before the deploy");
    let deploys: Vec<usize> = workflow
        .match_indices("uses: actions/deploy-pages@")
        .map(|(at, _)| at)
        .collect();
    assert_eq!(deploys.len(), 2, "one deploy and one retry");
    assert!(upload < wait && wait < deploys[0]);
    assert!(workflow.contains("continue-on-error: true"));
    assert_eq!(
        workflow
            .matches("if: steps.deployment.outcome == 'failure'")
            .count(),
        2,
        "the retry and its wait run only when the first deploy failed"
    );
    assert!(workflow.contains("steps.deployment_retry.outputs.page_url"));
}

#[test]
fn the_demo_assets_come_from_the_installed_release() {
    let workflow = read(".github/workflows/static.yml");
    let tag = workflow.find(DEMO_TAG_LINE).expect("no tag line");
    let fetch = workflow.find(DEMO_FETCH_LINE).expect("no tag fetch");
    let remove = workflow
        .find("rm -rf examples/demo/burger")
        .expect("burger/ isn't cleared before the checkout");
    let checkout = workflow.find(DEMO_CHECKOUT_LINE).expect("no tag checkout");
    let copy = workflow.find(&format!("cp {DEMO_SOURCE}")).unwrap();
    let pack = workflow.find(BURGER_PACK).unwrap();
    assert!(tag < fetch && fetch < remove && remove < checkout);
    assert!(checkout < copy && checkout < pack);

    let output = Command::new("sh")
        .arg("-c")
        .arg(format!("{DEMO_TAG_LINE}; printf %s \"$tag\""))
        .current_dir(repository())
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&output.stdout), installer_default());
}

/// The page's `release-testing` section, from its opening tag to its end.
fn release_testing_section(page: &str) -> &str {
    let start = page
        .find("<section id=\"release-testing\"")
        .expect("the page has no release-testing section");
    let end = start + page[start..].find("</section>").unwrap();
    &page[start..end]
}

/// Every `X.Y.Z` version a text names, as numbers.
fn versions_named(text: &str) -> Vec<(u64, u64, u64)> {
    text.split(|c: char| !(c.is_ascii_digit() || c == '.'))
        .filter_map(|word| {
            let parts: Vec<&str> = word.trim_matches('.').split('.').collect();
            match parts.as_slice() {
                [major, minor, patch] => Some((
                    major.parse().ok()?,
                    minor.parse().ok()?,
                    patch.parse().ok()?,
                )),
                _ => None,
            }
        })
        .collect()
}

/// How a release is tested follows the case for scrutiny, shows the newest
/// release's record and names no release older than the one the installer
/// fetches, so a promotion can't leave it describing the last one (#979).
#[test]
fn the_release_testing_section_shows_the_installed_release() {
    let page = read("docs/website/index.html");
    let ids: Vec<String> = section_ids(&page).into_iter().flatten().collect();
    let position = |id: &str| ids.iter().position(|i| i == id);
    assert_eq!(
        position("release-testing"),
        position("scrutiny").map(|scrutiny| scrutiny + 1),
        "the release-testing section should come straight after the scrutiny section"
    );
    let section = release_testing_section(&page);
    let installed = installer_default();
    let current = versions_named(&installed)[0];
    let named = versions_named(&strip_tags(section));
    assert!(
        named.contains(&current),
        "the release-testing section doesn't name {installed}"
    );
    for version in named {
        assert!(
            version >= current,
            "the release-testing section names {version:?}, older than {installed}; \
             refresh it (docs/releasing.md, step 10)"
        );
    }
    let log = read("docs/release-log.md");
    let newest = log
        .lines()
        .find(|line| line.starts_with("## "))
        .expect("the release log has no entries");
    assert!(
        newest.starts_with(&format!("## {}:", installed.trim_start_matches('v'))),
        "the release log's newest entry is {newest:?}, not {installed}"
    );
    for link in ["docs/release-log.md", "docs/testing.md#before-a-release"] {
        assert!(
            section.contains(link),
            "the release-testing section doesn't link {link}"
        );
    }
}

/// Release step 9 profiles one release of every minor series against the
/// last profiled one (#2488): the newest `X.Y.0` in the release log needs a
/// `docs/qualification/*-vX.Y.*-profile` record, from any release of that
/// series, so a skipped profile shows up before the next minor release.
#[test]
fn the_newest_minor_release_has_a_profile_record() {
    let log = read("docs/release-log.md");
    let (major, minor, _) = log
        .lines()
        .filter(|line| line.starts_with("## "))
        .filter_map(|line| versions_named(line).into_iter().next())
        .find(|&(_, _, patch)| patch == 0)
        .expect("the release log names no minor release");
    let series = format!("-v{major}.{minor}.");
    let records: Vec<String> = std::fs::read_dir(repository().join("docs/qualification"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.contains(&series) && name.contains("-profile"))
        .collect();
    assert!(
        !records.is_empty(),
        "no docs/qualification/*{series}*-profile record for the {major}.{minor} series; \
         run scripts/release/qualify-profile.sh (docs/releasing.md, step 9)"
    );
}

/// Every `<img>` tag in `html`, from `<img` to its closing `>`.
fn img_tags(html: &str) -> Vec<&str> {
    html.match_indices("<img")
        .map(|(start, _)| {
            let end = start + html[start..].find('>').unwrap();
            &html[start..=end]
        })
        .collect()
}

/// The value of `name="…"` in one tag, if the tag has it.
fn attribute<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
    let marker = format!(" {name}=\"");
    let start = tag.find(&marker)? + marker.len();
    let end = start + tag[start..].find('"')?;
    Some(&tag[start..end])
}

/// Where the homepage keeps its copies of the soak records' charts.
const SOAK_CHARTS: &str = "docs/website/assets/soak";

/// The release-testing section shows the installed release's soak charts:
/// memory for an app soak and memory plus job rate for a job soak, each a
/// byte-for-byte copy of a chart in a committed qualification record, each
/// linked to that record, and nothing left over from an older release
/// (#979). The Pages workflow publishes only `docs/website/`, so the page
/// can't point into `docs/qualification/` directly.
#[test]
fn the_release_testing_section_shows_the_installed_release_s_soak_charts() {
    let page = read("docs/website/index.html");
    let section = release_testing_section(&page);
    assert!(
        !section.contains("TODO(#979)"),
        "the release-testing section still has the charts placeholder"
    );
    let installed = installer_default();
    let mut shown = Vec::new();
    for tag in img_tags(section) {
        let source = attribute(tag, "src").expect("a chart has no src");
        let Some(chart) = source.strip_prefix("assets/soak/") else {
            continue;
        };
        let (directory, file) = chart
            .split_once('/')
            .unwrap_or_else(|| panic!("{source} isn't assets/soak/<record>-charts/<chart>.svg"));
        let record = directory
            .strip_suffix("-charts")
            .unwrap_or_else(|| panic!("{source} isn't in a <record>-charts directory"));
        assert!(
            record.contains(&format!("-{installed}-")),
            "{source} comes from another release's record, not {installed}'s; \
             refresh the charts (docs/releasing.md, step 10)"
        );
        let copy = std::fs::read(repository().join("docs/website").join(source))
            .unwrap_or_else(|error| panic!("{source} isn't in docs/website: {error}"));
        let original = std::fs::read(
            repository()
                .join("docs/qualification")
                .join(directory)
                .join(file),
        )
        .unwrap_or_else(|error| panic!("{source} has no original in docs/qualification: {error}"));
        assert!(
            copy == original,
            "{source} differs from docs/qualification/{directory}/{file}; copy it again"
        );
        assert!(
            attribute(tag, "alt").is_some_and(|alt| !alt.trim().is_empty()),
            "{source} has no alt text"
        );
        for size in ["width", "height"] {
            assert!(
                attribute(tag, size).is_some(),
                "{source} has no {size}, so the page jumps as it loads"
            );
        }
        assert_eq!(
            attribute(tag, "loading"),
            Some("lazy"),
            "{source} should load only when the results are opened"
        );
        assert!(
            section.contains(&format!("docs/qualification/{record}.md")),
            "the release-testing section doesn't link {record}.md, the record {source} comes from"
        );
        shown.push(format!("{directory}/{file}"));
    }
    // A job soak's record is `…-job-qualification` up to 0.2.8 and
    // `…-jobs-final` (or `…-jobs-fast` for a patch release) from 0.3.0.
    let job_soak = |s: &str| s.contains("job-qualification") || s.contains("-jobs-");
    let app_soak = |s: &str| s.contains("sustained");
    for (kind, is_kind) in [
        ("app soak", &app_soak as &dyn Fn(&str) -> bool),
        ("job soak", &job_soak),
    ] {
        for file in ["rss.svg", "fds.svg", "cpu.svg"] {
            assert!(
                shown.iter().any(|s| is_kind(s) && s.ends_with(file)),
                "the release-testing section shows no {file} from the {kind}"
            );
        }
    }
    assert!(
        shown.iter().any(|s| job_soak(s) && s.ends_with("jobs.svg")),
        "the release-testing section shows no job-rate chart from the job soak"
    );
    let mut on_disk = Vec::new();
    for directory in std::fs::read_dir(repository().join(SOAK_CHARTS)).unwrap() {
        let directory = directory.unwrap().path();
        for file in std::fs::read_dir(&directory).unwrap() {
            let file = file.unwrap().path();
            on_disk.push(format!(
                "{}/{}",
                directory.file_name().unwrap().to_string_lossy(),
                file.file_name().unwrap().to_string_lossy()
            ));
        }
    }
    on_disk.sort();
    shown.sort();
    assert_eq!(
        on_disk, shown,
        "{SOAK_CHARTS} should hold exactly the charts the page shows; remove the old release's"
    );
}

/// The charts are 720 px wide, wider than a phone: they scale down with the
/// column instead of pushing the page sideways (#979).
#[test]
fn soak_charts_shrink_to_fit_a_phone() {
    let style = read("docs/website/style.css");
    let rule = style
        .lines()
        .find(|line| line.starts_with(".soak-chart img"))
        .expect("style.css has no .soak-chart img rule");
    for declaration in ["max-width: 100%", "height: auto"] {
        assert!(
            rule.contains(declaration),
            ".soak-chart img should have {declaration}: {rule}"
        );
    }
}

/// A release pipeline step is a bold title, bare text and sometimes `<code>`.
/// As grid items, each of those took its own cell, so the description fell
/// into the narrow number column one word to a line. The steps lay out as
/// blocks, with the number in the left padding.
#[test]
fn release_pipeline_steps_flow_as_one_paragraph() {
    let style = read("docs/website/style.css");
    let rules: Vec<&str> = style
        .lines()
        .filter(|line| line.trim_start().starts_with(".release-pipeline li"))
        .collect();
    assert!(
        !rules.is_empty(),
        "style.css has no .release-pipeline li rule"
    );
    for rule in rules {
        assert!(
            !rule.contains("grid"),
            "a grid splits a step's title and text into separate cells: {rule}"
        );
    }
}

/// The "Built differently" section: the `<section id="why">` element.
fn why_section(page: &str) -> &str {
    let start = page
        .find("<section id=\"why\"")
        .expect("the page has no #why section");
    &page[start..start + page[start..].find("</section>").unwrap()]
}

/// The slides of the "Built differently" carousel, in order, each from its
/// `<li>` to the next.
fn why_slides(section: &str) -> Vec<&str> {
    section.split("<li class=\"why-slide\"").skip(1).collect()
}

/// The number of slides as the prose around the carousel spells it.
const SLIDE_COUNT_WORD: &str = "seven";

/// The seven differences come first after the hero, under the whitepaper's
/// band, which names three of them. Each is a short
/// punchline, two sentences and a drawing. The list works without script;
/// `assets/why-carousel.js` turns it into a slideshow. The first, from 0.2.8,
/// says it was built for AI agents from the start (#1731); the last, from
/// 0.2.7, is the one about reading the recipe (#1578).
#[test]
fn seven_differences_come_straight_after_the_hero() {
    let page = read("docs/website/index.html");
    let ids: Vec<String> = section_ids(&page).into_iter().flatten().collect();
    let position = |id: &str| ids.iter().position(|i| i == id).unwrap();
    assert_eq!(position("intro") + 1, position("why"), "{ids:?}");
    assert!(
        page.find("<aside id=\"whitepaper\"") < page.find("<section id=\"why\""),
        "the whitepaper's band comes before the differences"
    );

    let section = why_section(&page);
    assert!(section.contains("data-carousel"));
    let slides = why_slides(section);
    assert_eq!(slides.len(), 7, "the section should show seven differences");
    assert!(
        slides[0].starts_with(" id=\"why-ai-agents\""),
        "the first difference is the AI-agent one"
    );
    assert!(
        slides[6].contains(">Your agent can read the recipe.</h3>"),
        "the last difference is the recipe one"
    );
    for slide in slides {
        assert_eq!(slide.matches("<h3 class=\"why-punchline\">").count(), 1);
        assert_eq!(slide.matches("<p>").count(), 1);
        assert_eq!(slide.matches("<svg").count(), 1);
        let svg = &slide[slide.find("<svg").unwrap()..];
        let svg = &svg[..svg.find('>').unwrap()];
        assert!(
            svg.contains("aria-hidden=\"true\"") && svg.contains("viewBox="),
            "the drawing is decorative and scales: {svg}"
        );
        let text = &slide[slide.find("<p>").unwrap()..slide.find("</p>").unwrap()];
        let text = decode(&strip_tags(text));
        let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
        let sentences = text.matches(". ").count() + usize::from(text.ends_with('.'));
        assert_eq!(sentences, 2, "each difference is two sentences: {text:?}");
    }
}

/// The page says why Reliaburger asks to be trusted: for scrutiny anyone can
/// repeat, not for popularity. The case follows the install, with how a
/// release is tested straight after it, and every paragraph or table cell
/// that quotes a number links where the number comes from, so nothing on it
/// is a claim a reader has to take on trust. Each part of the answer also
/// says what doesn't exist yet.
#[test]
fn the_scrutiny_section_follows_the_install_and_sources_every_number() {
    let page = read("docs/website/index.html");
    let ids: Vec<String> = section_ids(&page).into_iter().flatten().collect();
    let position = |id: &str| ids.iter().position(|i| i == id).unwrap();
    assert_eq!(position("install") + 1, position("scrutiny"), "{ids:?}");
    assert_eq!(
        position("scrutiny") + 1,
        position("release-testing"),
        "{ids:?}"
    );

    let start = page.find("<section id=\"scrutiny\"").unwrap();
    let section = &page[start..start + page[start..].find("</section>").unwrap()];
    let mut checked = 0;
    for (open, close) in [("<p", "</p>"), ("<td", "</td>")] {
        for (at, _) in section.match_indices(open) {
            let block = &section[at..at + section[at..].find(close).unwrap()];
            let text = decode(&strip_tags(block));
            if text.chars().any(|c| c.is_ascii_digit()) {
                checked += 1;
                assert!(
                    block.contains("<a href=\"https://"),
                    "a number with no source: {text:?}"
                );
            }
        }
    }
    assert!(checked >= 5, "the section should quote its numbers");
    let rows = section.matches("<tr><th scope=\"row\">").count();
    assert_eq!(rows, 4, "the four parts of the answer");
    assert_eq!(
        section.matches("<td>").count(),
        rows * 2,
        "each part says what exists and what doesn't yet"
    );
}

/// The evidence band puts four numbers in large type before the sections that
/// back them. Like the scrutiny section's, each links where it comes from: a
/// section of this page or a committed record.
#[test]
fn the_evidence_band_links_every_number() {
    let page = read("docs/website/index.html");
    let start = page
        .find("<aside id=\"evidence\" class=\"numbers-band\"")
        .expect("no evidence band");
    assert!(
        start < page.find("<section id=\"scrutiny\"").unwrap(),
        "the band comes before the evidence sections"
    );
    let band = &page[start..start + page[start..].find("</aside>").unwrap()];
    let numbers: Vec<&str> = band.split("<div><dt>").skip(1).collect();
    assert_eq!(numbers.len(), 4, "the band shows four numbers");
    for number in numbers {
        let number = &number[..number.find("</div>").unwrap()];
        let href = number
            .split("<a href=\"")
            .nth(1)
            .map(|rest| &rest[..rest.find('"').unwrap()])
            .unwrap_or_else(|| panic!("a number with no source: {number}"));
        match href.strip_prefix('#') {
            Some(id) => assert!(
                page.contains(&format!("<section id=\"{id}\"")),
                "the band links #{id}, which isn't a section"
            ),
            None => {
                let record = href
                    .strip_prefix("https://github.com/reliaburger/reliaburger/blob/main/")
                    .unwrap_or_else(|| panic!("{href} isn't a record in this repository"));
                let record = record.split('#').next().unwrap();
                assert!(repository().join(record).is_file(), "{record} is missing");
            }
        }
    }
}

/// The blocks of `page` (paragraphs, headings, table cells and the evidence
/// band's entries) whose text contains `needle`, each with its tags still on.
fn blocks_containing<'a>(page: &'a str, needle: &str) -> Vec<&'a str> {
    let mut blocks = Vec::new();
    for (open, close) in [
        ("<p", "</p>"),
        ("<h2", "</h2>"),
        ("<td", "</td>"),
        ("<div><dt>", "</div>"),
    ] {
        for (at, _) in page.match_indices(open) {
            // `<p` also matches `<path` and `<pre`.
            let next = page[at + open.len()..].chars().next();
            if !open.ends_with('>') && !matches!(next, Some('>' | ' ')) {
                continue;
            }
            let Some(end) = page[at..].find(close) else {
                continue;
            };
            let block = &page[at..at + end];
            if decode(&strip_tags(block)).contains(needle) {
                blocks.push(block);
            }
        }
    }
    blocks
}

/// Claims carry the caveats other pages of ours state (#2550). The site's
/// strength is that its claims can be checked, so a claim the whitepaper or
/// the features page qualifies says so here too, in a few words with a link
/// to the full statement:
///
/// - the day run's tasks were no-op host jobs, which do no work (whitepaper
///   §5.2, and the day run's record);
/// - every fault needs an operator opt-in on each node and `--acknowledge`
///   (the features page's chaos rows, the manual's chaos chapter);
/// - host jobs have no isolation (the features page's "Host jobs" row).
#[test]
fn homepage_claims_carry_their_caveats() {
    let page = read("docs/website/index.html");
    let words = |block: &str| {
        decode(&strip_tags(block))
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    };

    let day_run = blocks_containing(&page, DAY_RUN_COUNT);
    assert!(
        day_run.len() >= 3,
        "the band, the jobs heading and its paragraph quote the day run"
    );
    for block in &day_run {
        let text = words(block);
        assert!(
            text.contains("no-op"),
            "the day run's count should say its tasks were no-ops: {text:?}"
        );
    }
    let whitepaper =
        "https://github.com/reliaburger/reliaburger/blob/main/docs/whitepaper.md#52-job";
    let record = format!(
        "https://github.com/reliaburger/reliaburger/blob/main/docs/qualification/{DAY_RUN_RECORD}.md"
    );
    for block in day_run.iter().filter(|block| !block.starts_with("<h2")) {
        assert!(
            block.contains(whitepaper) || block.contains(&record),
            "the day run's count should link the full statement: {}",
            words(block)
        );
    }
    assert!(
        day_run
            .iter()
            .any(|block| block.contains(whitepaper) && words(block).contains("do no work")),
        "beside the count, say the tasks do no work and link the whitepaper"
    );

    let section = why_section(&page);
    let slide = |id: &str| {
        why_slides(section)
            .into_iter()
            .find(|slide| slide.starts_with(&format!(" id=\"{id}\"")))
            .unwrap_or_else(|| panic!("no #{id} slide"))
    };
    let chaos = slide("why-chaos");
    let text = words(chaos);
    assert!(
        text.contains("opt in") && text.contains("--acknowledge"),
        "the chaos difference should say each node opts in and every fault needs --acknowledge: {text:?}"
    );
    assert!(
        chaos.contains("docs/manual/05_chaos.md#") || chaos.contains("features#chaos"),
        "the chaos difference should link where the opt-in is stated in full"
    );

    let jobs = slide("why-jobs");
    assert!(
        words(jobs).contains("no isolation"),
        "the jobs difference should say host commands have no isolation: {:?}",
        words(jobs)
    );
    let start = page.find("<section id=\"job-throughput\"").unwrap();
    let throughput = &page[start..start + page[start..].find("</section>").unwrap()];
    let intro = blocks_containing(throughput, "straight on the host");
    assert_eq!(intro.len(), 1, "the jobs section's intro offers host jobs");
    assert!(
        words(intro[0]).contains("no isolation"),
        "the jobs section's intro should say host jobs have no isolation: {:?}",
        words(intro[0])
    );
}

/// The first difference (#1731): Reliaburger was built for AI agents from the
/// start, not retrofitted. `bun` is already "the one agent every node runs"
/// on the slide after it, so every "agent" here is an AI agent, your agent or
/// part of a `relish agent` command. It links the page for agents and the
/// gym's exit-test record, and claims nothing 0.2.8 hasn't shipped: no
/// proposals or guardrails (#1682).
#[test]
fn the_first_difference_is_that_it_was_built_for_ai_agents() {
    let page = read("docs/website/index.html");
    let section = why_section(&page);
    let slide = why_slides(section)[0];
    assert!(
        slide.contains(
            "<h3 class=\"why-punchline\">Native to AI agents from day one, not bolted on.</h3>"
        ),
        "{slide}"
    );
    assert!(
        why_slides(section)[1].contains("the one agent every node runs"),
        "the slide after it still calls bun the agent every node runs"
    );

    let record = "docs/qualification/2026-11-06-v0.2.7-exit-test.md";
    for href in [
        "agents#measuring-an-agent-on-your-cluster".to_string(),
        format!("https://github.com/reliaburger/reliaburger/blob/main/{record}"),
    ] {
        assert!(
            slide.contains(&format!("<a href=\"{href}\">")),
            "the slide doesn't link {href}"
        );
    }
    assert!(repository().join(record).is_file(), "{record} is missing");
    assert!(read(record).contains("**Verdict: the exit test passes.**"));

    // The split leaves the rest of the `<li>` tag at the front.
    let text = decode(&strip_tags(&slide[slide.find('>').unwrap() + 1..]));
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    for command in ["relish agent", "relish mcp"] {
        assert!(text.contains(command), "the slide doesn't name {command}");
    }
    for (at, _) in text.match_indices("agent") {
        let before = &text[..at];
        assert!(
            ["AI ", "your ", "relish "]
                .iter()
                .any(|word| before.ends_with(word)),
            "an ambiguous \"agent\" after {:?}",
            &before[before.len().saturating_sub(30)..]
        );
    }
    let lower = text.to_lowercase();
    for unshipped in ["proposal", "guardrail", "relish gym"] {
        assert!(!lower.contains(unshipped), "the slide claims {unshipped:?}");
    }
}

/// The drawings are inline and animated by the site's own CSS, so nothing in
/// the section loads from anywhere else, and reduced motion stills them. A
/// slide may link out: a link loads nothing until it's followed.
#[test]
fn the_differences_load_nothing_and_respect_reduced_motion() {
    let page = read("docs/website/index.html");
    let section = why_section(&page);
    let mut unlinked = String::new();
    let mut rest = section;
    while let Some(at) = rest.find("<a ") {
        unlinked.push_str(&rest[..at]);
        let tag = &rest[at..at + rest[at..].find('>').unwrap()];
        let href = attribute(tag, "href").expect("a link with no href");
        assert!(
            href.starts_with("https://github.com/reliaburger/reliaburger/") || !href.contains(':'),
            "a slide links outside the project: {href}"
        );
        rest = &rest[at + tag.len()..];
    }
    unlinked.push_str(rest);
    for external in [
        "http:", "https:", "//", "<img", "<script", "<link", "<use", "url(", "href=",
    ] {
        assert!(
            !unlinked.contains(external),
            "the #why section contains {external:?}"
        );
    }
    assert!(page.contains("<script src=\"./assets/why-carousel.js\" defer></script>"));
    let script = read("docs/website/assets/why-carousel.js");
    for needle in [
        "aria-live",
        "prefers-reduced-motion",
        "aria-roledescription",
    ] {
        assert!(script.contains(needle), "why-carousel.js lacks {needle:?}");
    }
    // Every class a drawing animates with has its rule in the stylesheet. The
    // `<svg>` element's own classes only name the drawing, so they're skipped.
    let style = read("docs/website/style.css");
    for slide in why_slides(section) {
        let svg = &slide[slide.find("<svg").unwrap()..slide.find("</svg>").unwrap()];
        for classes in svg.split("class=\"").skip(2) {
            for class in classes[..classes.find('"').unwrap()].split_whitespace() {
                assert!(
                    style.contains(&format!(".{class} ")) || style.contains(&format!(".{class},")),
                    "style.css has no rule for .{class}"
                );
            }
        }
    }
    let reduced = style
        .split("@media (prefers-reduced-motion: reduce)")
        .skip(1)
        .any(|block| {
            block[..block.find('}').unwrap()].contains(".why-art * { animation: none !important;")
        });
    assert!(
        reduced,
        "style.css should stop the drawings' animation for reduced motion"
    );
}

/// The carousel script counts the slides it finds, so a new one needs no
/// script change, and its Pause and Play button stays (#1552). The footer and
/// the site's README say how many differences there are, so they follow the
/// count; the script and the section's comment don't name one to go stale.
#[test]
fn the_carousel_counts_its_slides_and_keeps_pause_and_play() {
    let page = read("docs/website/index.html");
    let slides = why_slides(why_section(&page)).len();
    let words = ["", "one", "two", "three", "four", "five", "six", "seven"];
    assert_eq!(words[slides], SLIDE_COUNT_WORD);

    let script = read("docs/website/assets/why-carousel.js");
    assert!(script.contains("var slides = Array.prototype.slice.call(list.children);"));
    assert!(script.contains("index + 1 + \" of \" + slides.length"));
    for needle in [
        "button(\"why-toggle\", \"Pause\")",
        "stopped ? \"Play\" : \"Pause\"",
        "aria-pressed",
        "event.pointerType !== \"mouse\"",
    ] {
        assert!(script.contains(needle), "why-carousel.js lacks {needle:?}");
    }
    let comment = &page[page.find("<!-- ").unwrap()..page.find("<section id=\"why\"").unwrap()];
    let comment = &comment[comment.rfind("<!--").unwrap()..];
    for (name, text) in [
        ("why-carousel.js", script.as_str()),
        ("the comment", comment),
    ] {
        let text = text.to_lowercase();
        for word in &words[2..] {
            assert!(
                !text.contains(&format!("all {word} "))
                    && !text.contains(&format!("{word} differences")),
                "{name} names a slide count ({word})"
            );
        }
    }

    let footer = &page[page.find("<footer>").unwrap()..];
    assert!(
        footer.contains(&format!("the {SLIDE_COUNT_WORD} differences")),
        "the footer miscounts the differences"
    );
    let readme = read("docs/website/README.md");
    for phrase in [
        format!("plain list of {SLIDE_COUNT_WORD} architectural differences"),
        format!("{SLIDE_COUNT_WORD} dots"),
        format!("all {SLIDE_COUNT_WORD} stay stacked"),
    ] {
        assert!(
            readme.contains(&phrase),
            "docs/website/README.md lacks {phrase:?}"
        );
    }
}

/// The status `docs/features.toml` gives a feature, as the features page
/// shows it ("Alpha", "Beta", "Ready" or "Planned").
fn feature_status(name: &str) -> String {
    let features: toml::Table = toml::from_str(&read("docs/features.toml")).unwrap();
    let status = features["group"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|group| group["feature"].as_array().unwrap())
        .find(|feature| feature["name"].as_str() == Some(name))
        .unwrap_or_else(|| panic!("no feature {name:?} in docs/features.toml"))["status"]
        .as_str()
        .unwrap()
        .to_string();
    let mut letters = status.chars();
    letters
        .next()
        .unwrap()
        .to_uppercase()
        .chain(letters)
        .collect()
}

/// The install section's tabs, in the maintainer's order and words
/// (5 December 2026).
const INSTALL_TABS: [&str; 4] = [
    "Ask your agent",
    "Install on existing OS",
    "Install on bare metal",
    "Install CLI with Homebrew",
];

/// The install section has a tab with one prompt for an agent that sends it
/// to the playbook on `/agents` (#1579), and one with the one-line install.
/// They're radio buttons, so they switch without a script. The agent's tab
/// comes first and is the one chosen when the page loads, but only while
/// agent-guided setup is Beta or better on the features page (#2551): if
/// the feature drops to Alpha this test fails, and the one-line install
/// goes first. The agent's panel says the status and links its row.
#[test]
fn the_install_section_offers_the_one_line_install_and_an_agent_prompt() {
    let page = read("docs/website/index.html");
    let section = &page[page.find("<section id=\"install\"").unwrap()..];
    let section = &section[..section.find("</section>").unwrap()];
    let positions: Vec<usize> = INSTALL_TABS
        .iter()
        .map(|tab| {
            section
                .find(&format!(">{tab}</label>"))
                .unwrap_or_else(|| panic!("no {tab:?} tab"))
        })
        .collect();
    assert!(
        positions.windows(2).all(|pair| pair[0] < pair[1]),
        "the tabs are in the order {INSTALL_TABS:?}"
    );
    let status = feature_status("Agent-guided setup");
    assert!(
        status == "Beta" || status == "Ready",
        "agent-guided setup is {status}: put the one-line install's tab first (#2551)"
    );
    assert!(section.contains("id=\"install-agent\" checked>"));
    assert_eq!(section.matches(" checked>").count(), 1, "one tab is chosen");
    let panel = &section[section.find("install-panel-agent").unwrap()..];
    let panel = &panel[..panel.find("install-panel-tyres").unwrap()];
    assert!(
        panel.contains(&format!(
            "<a href=\"features#cluster-agent-guided-setup\">{status}</a>"
        )),
        "the agent's panel says it's {status} and links the feature's row"
    );
    let features = read("docs/website/features.html");
    assert!(features.contains("<tr id=\"cluster-agent-guided-setup\">"));
    let prompt = &section[section.find("<code data-agent-prompt>").unwrap()..];
    let prompt = &prompt["<code data-agent-prompt>".len()..prompt.find("</code>").unwrap()];
    assert_eq!(prompt, AGENT_PROMPT);
    // The page the prompt names is the one generated from the agent chapter,
    // and it carries the playbook.
    let agents = read("docs/website/agents.html");
    assert!(agents.contains("Setting up a cluster for your human"));
    assert!(!section.contains("<script"), "the tabs need no script");
}

/// A tab installs the CLI with Homebrew (#1583): the tap, then the
/// quickstart. It comes after the one-line install, and each tab has its
/// own style rule.
#[test]
fn the_install_section_offers_homebrew_after_the_one_line_install() {
    let page = read("docs/website/index.html");
    let section = &page[page.find("<section id=\"install\"").unwrap()..];
    let section = &section[..section.find("</section>").unwrap()];
    let tyres = section.find(">Install on existing OS</label>").unwrap();
    let homebrew = section
        .find(">Install CLI with Homebrew</label>")
        .expect("no Homebrew tab");
    assert!(
        tyres < homebrew,
        "the one-line install comes before Homebrew"
    );
    let panel = &section[section.find("install-panel-homebrew").unwrap()..];
    let panel = &panel[..panel.find("</pre>").unwrap()];
    let brew = panel.find("brew install reliaburger/tap/relish").unwrap();
    let quickstart = panel.find("relish setup --quickstart").unwrap();
    assert!(brew < quickstart, "install the CLI, then build the cluster");
    let style = read("docs/website/style.css");
    assert!(style.contains("#install-homebrew:checked ~ .install-panel-homebrew"));
}

/// A tab installs on bare metal (#407): the four appliance commands, each
/// parsed by the netboot test, the warning that the installer erases a disk,
/// and links down to the netboot section and to the manual's appliance
/// chapter. It comes after the one-line install, and says which release
/// added it.
#[test]
fn the_install_section_offers_bare_metal_after_the_one_line_install() {
    let page = read("docs/website/index.html");
    let section = &page[page.find("<section id=\"install\"").unwrap()..];
    let section = &section[..section.find("</section>").unwrap()];
    let tyres = section.find(">Install on existing OS</label>").unwrap();
    let hardware = section
        .find(">Install on bare metal</label>")
        .expect("no bare-metal tab");
    assert!(
        tyres < hardware,
        "bare metal comes after the one-line install"
    );
    let panel = &section[section.find("install-panel-hardware").unwrap()..];
    let commands = marked_commands(panel, "data-netboot");
    for expected in [
        "relish image download",
        "sudo relish netboot",
        "relish machines",
        "relish machines claim",
    ] {
        assert!(
            commands.iter().any(|command| command.starts_with(expected)),
            "the panel lacks `{expected}`: {commands:?}"
        );
    }
    let text = decode(&strip_tags(panel));
    for needed in [
        "erases the largest built-in disk",
        "2 GiB",
        "8 GB",
        "New in 0.3.0",
    ] {
        assert!(text.contains(needed), "the panel doesn't say {needed:?}");
    }
    assert!(panel.contains("href=\"#netboot\""));
    assert!(panel.contains("docs/manual/17_appliance.md"));
    let style = read("docs/website/style.css");
    assert!(style.contains("#install-hardware:checked ~ .install-panel-hardware"));
}

/// The netboot section says what hardware works: the machine it's tested on,
/// the network cards the installer drives, that Secure Boot must be off, and
/// that Raspberry Pis aren't supported yet (#1971).
#[test]
fn the_netboot_section_says_what_hardware_works() {
    let page = read("docs/website/index.html");
    let section = &page[page.find("<section id=\"netboot\"").unwrap()..];
    let section = &section[..section.find("</section>").unwrap()];
    let text = decode(&strip_tags(section));
    for needed in [
        "Dell Wyse 3040",
        "RTL8111",
        "I219",
        "tg3",
        "USB Ethernet",
        "Secure Boot",
        "Raspberry Pi",
    ] {
        assert!(text.contains(needed), "the section doesn't say {needed:?}");
    }
    assert!(section.contains("https://github.com/reliaburger/reliaburger/issues/1971"));
}

// --- Built for humans and their agents (#1578) -----------------------------

/// The text of every `<code ATTRIBUTE>` element on `page`, tags stripped
/// and entities decoded.
fn marked_commands(page: &str, attribute: &str) -> Vec<String> {
    let open = format!("<code {attribute}>");
    page.split(open.as_str())
        .skip(1)
        .map(|rest| decode(&strip_tags(&rest[..rest.find("</code>").unwrap()])))
        .collect()
}

/// An agent reading the homepage meets its own page first: one line above
/// the masthead that links `/agents`, its Markdown and `llms.txt`, all three
/// of them files this directory publishes.
#[test]
fn the_homepage_opens_with_a_line_for_agents() {
    let page = read("docs/website/index.html");
    let start = page
        .find("<aside class=\"agent-banner\"")
        .expect("no agent banner");
    assert!(
        start < page.find("<header class=\"masthead\"").unwrap(),
        "the agent banner should come before the masthead"
    );
    let banner = &page[start..start + page[start..].find("</aside>").unwrap()];
    let text = decode(&strip_tags(banner));
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(
        text.starts_with("Are you an AI agent? Start here"),
        "{text:?}"
    );
    for href in ["agents", "agents.md", "llms.txt"] {
        assert!(
            banner.contains(&format!("href=\"{href}\"")),
            "the banner doesn't link {href}"
        );
        assert!(
            published_file("index.html", href).is_some_and(|file| file.is_file()),
            "{href} isn't published"
        );
    }
    assert!(
        banner.contains("<a href=\"agents\">Start here</a>"),
        "\"Start here\" goes to /agents"
    );
    assert!(read("docs/website/llms.txt").starts_with("# Reliaburger\n"));
}

/// The title says who the platform is built for: AI agents are the ones that
/// run it. The line under it says what a person gets.
#[test]
fn the_hero_says_who_it_is_built_for() {
    let page = read("docs/website/index.html");
    let intro = &page[page.find("<section id=\"intro\"").unwrap()..];
    let intro = &intro[..intro.find("</section>").unwrap()];
    let title = intro
        .find("<h1 id=\"title\">The container platform<br> built for AI agents to run.</h1>")
        .expect("the hero lacks the title");
    let headline = intro
        .find("<p class=\"headline-agents\">From hosts to apps in minutes.</p>")
        .expect("the hero lacks the headline");
    assert!(title < headline);
}

/// Every command the agent section shows parses with the real CLI. They're
/// 0.2.7 commands, so the installed-release check wants the section to say
/// so, which `every_advertised_command_exists_in_the_installed_release`
/// covers.
#[test]
fn every_agent_section_command_parses_with_the_real_cli() {
    let page = read("docs/website/index.html");
    let start = page
        .find("<section id=\"debug\"")
        .expect("no #debug section");
    let section = &page[start..start + page[start..].find("</section>").unwrap()];
    let commands = marked_commands(section, "data-agent-command");
    assert!(commands.len() >= 8, "too few commands: {commands:?}");
    assert_eq!(
        commands.len(),
        marked_commands(&page, "data-agent-command").len(),
        "data-agent-command belongs to the #debug section"
    );
    for command in &commands {
        assert!(command.starts_with("relish "), "{command:?}");
        parses(command).unwrap_or_else(|error| panic!("{command:?}: {error}"));
    }
    let heading = &section[section.find("<h2").unwrap()..section.find("</h2>").unwrap()];
    assert!(
        strip_tags(heading).contains("debug the platform, not just your app"),
        "{heading:?}"
    );
}

/// The agent section's recording isn't made yet (#1579). Until it is, the slot
/// says so and gives the player nothing to load; once it has a `data-cast`, it
/// needs a screen for the player like every other recording.
#[test]
fn the_agent_recording_slot_says_plainly_whether_there_is_a_recording() {
    let page = read("docs/website/index.html");
    let start = page
        .find("<figure id=\"agent-recording\"")
        .expect("no agent recording slot");
    let figure = &page[start..start + page[start..].find("</figure>").unwrap()];
    let tag = &figure[..figure.find('>').unwrap()];
    if tag.contains("data-cast=") {
        assert!(figure.contains("<div class=\"recording-screen\"></div>"));
        assert!(!figure.contains("recording-pending"));
    } else {
        assert!(
            !figure.contains("recording-screen"),
            "an empty screen with no cast"
        );
        assert!(figure.contains("class=\"recording-pending\""));
        let text = decode(&strip_tags(figure));
        assert!(text.contains("No recording yet"), "{text:?}");
        assert!(figure.contains("https://github.com/reliaburger/reliaburger/issues/1579"));
    }
}

/// `tour-player.js` sets up every figure with a cast the same way: it needs
/// a screen to draw on and a speed group to show. The agent recordings
/// arrived without a speed group, the script threw on them, and neither
/// played (#1874). Each recording needs both.
#[test]
fn every_recording_has_a_screen_and_speed_buttons() {
    let page = read("docs/website/index.html");
    let mut figures = 0;
    for (start, _) in page.match_indices("<figure ") {
        let figure = &page[start..start + page[start..].find("</figure>").unwrap()];
        let tag = &figure[..figure.find('>').unwrap()];
        if !(tag.contains("class=\"recording\"") && tag.contains("data-cast=")) {
            continue;
        }
        figures += 1;
        assert!(
            figure.contains("<div class=\"recording-screen\"></div>"),
            "no screen: {tag}"
        );
        assert!(
            figure.contains("class=\"recording-speed\"") && figure.contains("data-speed=\"1\""),
            "no speed buttons: {tag}"
        );
    }
    assert!(figures >= 4, "found only {figures} recordings");
}

/// The two agent recordings fold, so their sections read as a paragraph and a
/// choice. Each fold's summary is a poster: a few of the session's commands,
/// hidden from screen readers, under a label that says what opening it does
/// and what closing it does. Nothing in the fold needs a script of its own:
/// the player loads a recording when it scrolls into view, which a closed
/// fold never does.
#[test]
fn the_agent_recordings_fold_behind_a_poster() {
    let page = read("docs/website/index.html");
    let folds = details_ranges(&page);
    for (fold, figure) in [
        ("debug-recording-fold", "agent-recording"),
        ("act-recording-fold", "act-recording"),
    ] {
        let start = page
            .find(&format!("<details class=\"recording-fold\" id=\"{fold}\">"))
            .unwrap_or_else(|| panic!("no #{fold}"));
        let range = folds.iter().find(|range| range.start == start).unwrap();
        let body = &page[range.clone()];
        assert!(
            body.contains(&format!("<figure id=\"{figure}\"")),
            "#{figure} isn't inside #{fold}"
        );
        let summary = &body[body.find("<summary>").unwrap()..body.find("</summary>").unwrap()];
        assert!(summary.contains("<span class=\"poster-lines\" aria-hidden=\"true\">"));
        for label in ["Watch the recording", "Hide the recording"] {
            assert!(summary.contains(label), "#{fold}'s summary lacks {label:?}");
        }
        assert!(
            !summary.contains("<code"),
            "the poster's lines are decoration, not commands the tests parse"
        );
    }
    let style = read("docs/website/style.css");
    for rule in [
        ".recording-fold[open] .poster-lines",
        ".recording-fold summary:focus-visible",
    ] {
        assert!(style.contains(rule), "style.css has no {rule} rule");
    }
}

/// The site has a dark theme a visitor turns on with a button and keeps in
/// their browser. The button comes from the site's one shared script, so
/// there's no dead button without JavaScript, and the theme hangs off
/// `data-theme` on the root element. Every box the light theme paints dark
/// gets its own darker colour there, so a terminal still reads as a box.
#[test]
fn the_dark_theme_is_a_button_and_keeps_every_dark_box_dark() {
    let script = read("docs/website/assets/copy.js");
    for needle in [
        "\"theme-toggle\"",
        "localStorage.getItem(\"theme\")",
        "setAttribute(\"data-theme\", \"dark\")",
        "aria-pressed",
    ] {
        assert!(script.contains(needle), "copy.js lacks {needle:?}");
    }
    let page = read("docs/website/index.html");
    assert!(
        !page.contains("theme-toggle"),
        "the theme button comes from the script, not the markup"
    );
    let css = read("docs/website/style.css");
    let dark = ":root[data-theme=\"dark\"]";
    assert!(css.contains(&format!("{dark} {{ color-scheme: dark;")));
    for (selector, body) in css_rules(&css) {
        if selector.contains("data-theme") || !body.contains("background: var(--ink)") {
            continue;
        }
        // A comment above a rule comes back as part of its selector.
        let selector = selector.rsplit("*/").next().unwrap();
        for part in selector.split(',') {
            let part = part.trim();
            assert!(
                css.contains(&format!("{dark} {part},"))
                    || css.contains(&format!("{dark} {part} {{ background: var(--box)")),
                "`{part}` paints a dark box, but the dark theme doesn't repaint it"
            );
        }
    }
}

/// The `#act` section of the homepage: what 0.2.8 lets an agent do (#1690).
fn act_section(page: &str) -> &str {
    let start = page.find("<section id=\"act\"").expect("no #act section");
    &page[start..start + page[start..].find("</section>").unwrap()]
}

/// The agent sections follow the differences: what an agent
/// gets, then 0.2.8's showcase, then the debugging section. Every command the
/// showcase shows parses with the real CLI.
#[test]
fn every_act_section_command_parses_with_the_real_cli() {
    let page = read("docs/website/index.html");
    let ids: Vec<String> = section_ids(&page).into_iter().flatten().collect();
    let position = |id: &str| ids.iter().position(|i| i == id).unwrap();
    assert_eq!(
        [position("designed"), position("act"), position("debug")],
        [2, 3, 4],
        "what an agent gets, then #act, then #debug, after the differences: {ids:?}"
    );
    let section = act_section(&page);
    let commands = marked_commands(section, "data-act-command");
    assert!(commands.len() >= 10, "too few commands: {commands:?}");
    assert_eq!(
        commands.len(),
        marked_commands(&page, "data-act-command").len(),
        "data-act-command belongs to the #act section"
    );
    for command in &commands {
        assert!(command.starts_with("relish "), "{command:?}");
        parses(command).unwrap_or_else(|error| panic!("{command:?}: {error}"));
    }
}

/// Like the debugging section's, the showcase's recording slot says so
/// while there's no recording, and gives the player nothing to load.
#[test]
fn the_act_recording_slot_says_plainly_whether_there_is_a_recording() {
    let page = read("docs/website/index.html");
    let section = act_section(&page);
    let start = section
        .find("<figure id=\"act-recording\"")
        .expect("no #act recording slot");
    let figure = &section[start..start + section[start..].find("</figure>").unwrap()];
    let tag = &figure[..figure.find('>').unwrap()];
    if tag.contains("data-cast=") {
        assert!(figure.contains("<div class=\"recording-screen\"></div>"));
        assert!(!figure.contains("recording-pending"));
    } else {
        assert!(!figure.contains("recording-screen"));
        assert!(figure.contains("class=\"recording-pending\""));
        let text = decode(&strip_tags(figure));
        assert!(text.contains("No recording yet"), "{text:?}");
        assert!(figure.contains("https://github.com/reliaburger/reliaburger/issues/1690"));
    }
}

/// The `#designed` section of the homepage: what the platform gives an agent,
/// by name.
fn designed_section(page: &str) -> &str {
    let start = page
        .find("<section id=\"designed\"")
        .expect("no #designed section");
    &page[start..start + page[start..].find("</section>").unwrap()]
}

/// What 0.2.8 hasn't measured yet has a slot that names its issue and quotes
/// no number: the Kubernetes context comparison (#1679, for #1681).
#[test]
fn unmeasured_results_have_slots_that_claim_nothing() {
    let page = read("docs/website/index.html");
    let section = designed_section(&page);
    let slots: Vec<&str> = section
        .split("<aside class=\"measure-pending\"")
        .skip(1)
        .map(|rest| &rest[..rest.find("</aside>").unwrap()])
        .collect();
    let link = "https://github.com/reliaburger/reliaburger/issues/1679";
    let slot = slots
        .iter()
        .find(|slot| slot.contains(link))
        .expect("no pending slot for #1679");
    let text = decode(&strip_tags(slot));
    assert!(text.contains("Not measured yet"), "{text:?}");
    let without_issues = text.replace("#1679", "").replace("#1681", "");
    assert!(
        !without_issues.chars().any(|c| c.is_ascii_digit()),
        "the #1679 slot quotes a number: {text:?}"
    );
}

/// Every number in a piece of text, as written: digits, with any `.` or `,`
/// that sits between two digits (`3.1`, `12,000`).
fn numbers_in(text: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut numbers = Vec::new();
    let mut current = String::new();
    for (index, &c) in chars.iter().enumerate() {
        let joins_digits = (c == '.' || c == ',')
            && !current.is_empty()
            && chars.get(index + 1).is_some_and(char::is_ascii_digit);
        if c.is_ascii_digit() || joins_digits {
            current.push(c);
        } else if !current.is_empty() {
            numbers.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        numbers.push(current);
    }
    numbers
}

#[test]
fn numbers_in_keeps_decimals_and_thousands_together() {
    assert_eq!(
        numbers_in("Llama 3.1 8B got 7 of 36, 12,000 tokens. Done 9."),
        ["3.1", "8", "7", "36", "12,000", "9"]
    );
}

/// The local-model runs (#1687) are measured. Their slot names the record it
/// quotes in `data-record` and links it, and every number it states is one
/// that record holds, as the Kubernetes comparison page does with its record.
#[test]
fn the_local_model_slot_quotes_only_its_record() {
    let page = read("docs/website/index.html");
    let section = act_section(&page);
    let start = section
        .find("<aside class=\"measured\"")
        .expect("no measured slot in #act");
    let slot = &section[start..start + section[start..].find("</aside>").unwrap()];
    assert!(slot.contains("https://github.com/reliaburger/reliaburger/issues/1687"));
    let tag = &slot[..slot.find('>').unwrap()];
    let record = attribute(tag, "data-record").expect("the slot names no data-record");
    assert!(
        record.starts_with("docs/qualification/") && record.ends_with(".md"),
        "{record:?}"
    );
    assert!(
        slot.contains(&format!(
            "https://github.com/reliaburger/reliaburger/blob/main/{record}"
        )),
        "the slot should link {record}"
    );
    let held: std::collections::BTreeSet<String> = numbers_in(&read(record)).into_iter().collect();
    let text = decode(&strip_tags(slot)).replace("#1687", "");
    assert!(!text.contains("Not measured yet"), "{text:?}");
    let quoted = numbers_in(&text);
    assert!(
        !quoted.is_empty(),
        "a measured slot with no numbers: {text:?}"
    );
    for number in quoted {
        assert!(
            held.contains(&number),
            "the slot says {number}, which {record} doesn't: {text:?}"
        );
    }
}

/// The concept counts the page quotes are the budget the test in
/// `src/bin/relish.rs` holds the CLI to, so the page can't drift from it.
/// The section that quotes them also names what an agent gets, and each
/// command it names is one the installed release has, which
/// `every_advertised_command_exists_in_the_installed_release` covers.
#[test]
fn the_designed_section_quotes_the_concept_budget() {
    let budget: serde_json::Value =
        serde_json::from_str(&read("docs/testing/concept-budget.json")).unwrap();
    let page = read("docs/website/index.html");
    let section = designed_section(&page);
    for command in [
        "relish agent diagnose",
        "relish agent explain",
        "relish agent source",
        "relish agent patch",
        "relish agent propose",
        "relish mcp",
        "relish gym run",
        "relish token create --agent",
    ] {
        assert!(
            section.contains(&format!("<code>{command}</code>")),
            "the #designed section doesn't name `{command}`"
        );
    }
    let text = decode(&strip_tags(section));
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    for (key, words) in [
        ("resource_kinds", "resource kinds"),
        ("commands", "commands"),
    ] {
        let count = budget[key]["budget"].as_u64().unwrap();
        assert!(
            text.contains(&format!("{count} {words}")),
            "the #designed section should say \"{count} {words}\""
        );
    }
}

/// The install buttons on `/agents` and in the README add the server `relish
/// agent setup` writes, and the command they start parses with the real CLI.
#[test]
fn the_install_buttons_add_the_server_setup_writes() {
    use reliaburger::relish::agent::{guide, setup};
    let links = guide::install_links();
    let escape = |text: &str| text.replace('&', "&amp;").replace('"', "&quot;");

    let agents = read("docs/website/agents.html");
    for (label, link) in [
        ("Add to Cursor", &links.cursor),
        ("Add to VS Code", &links.vscode),
        ("Add to Goose", &links.goose),
    ] {
        assert!(
            agents.contains(&format!("href=\"{}\">{label}</a>", escape(link))),
            "/agents has no {label:?} button for {link}"
        );
    }
    let shown = marked_commands(&agents, "data-install-command");
    assert_eq!(shown, std::slice::from_ref(&links.claude_code));

    let readme = read("README.md");
    for link in [&links.cursor_web, &links.vscode_web] {
        assert!(
            readme.contains(&format!("]({link})")),
            "README lacks {link}"
        );
    }
    assert!(readme.contains(&format!("`{}`", links.claude_code)));
    assert!(readme.contains("https://reliaburger.com/agents#add-to-your-agent"));

    // What every button and the Claude Code line start.
    let server = setup::MCP_COMMAND_LINE.join(" ");
    assert!(links.claude_code.ends_with(&format!(" -- {server}")));
    parses(&server).unwrap_or_else(|error| panic!("{server:?}: {error}"));
}

/// `/agents` links its own sections by the slugs the generator gives them, so
/// every `#fragment` on it must land on an element with that `id`, and so must
/// the homepage's links into it.
#[test]
fn every_link_into_the_agents_page_lands() {
    let agents = read("docs/website/agents.html");
    let lands = |fragment: &str| agents.contains(&format!("id=\"{fragment}\""));
    let fragments: Vec<&str> = agents
        .split("href=\"#")
        .skip(1)
        .map(|rest| &rest[..rest.find('"').unwrap()])
        .collect();
    assert!(fragments.len() > 20, "too few: {fragments:?}");
    for fragment in fragments {
        assert!(
            lands(fragment),
            "/agents links #{fragment}, which isn't there"
        );
    }
    let page = read("docs/website/index.html");
    for rest in page.split("href=\"agents#").skip(1) {
        let fragment = &rest[..rest.find('"').unwrap()];
        assert!(
            lands(fragment),
            "the homepage links /agents#{fragment}, which isn't there"
        );
    }
    // "How we test" is a section of its own, and says what doesn't run.
    let start = agents
        .find("<section class=\"agents-section\" id=\"how-reliaburger-is-tested\">")
        .expect("no how-we-test section");
    let section = &agents[start..start + agents[start..].find("</section>").unwrap()];
    for needle in [
        "make ci",
        "full-ci",
        "make test-apple",
        "What none of that proves",
    ] {
        assert!(section.contains(needle), "how-we-test lacks {needle:?}");
    }
}

/// The file under `docs/website` that `href`, a link on `page`, lands on,
/// or `None` when it leaves the site or stays on the page. GitHub Pages
/// serves `NAME.html` at the bare `NAME` and `DIR/index.html` at `DIR/`,
/// which is how the site links its pages.
fn published_file(page: &str, href: &str) -> Option<PathBuf> {
    let site = url::Url::parse("https://reliaburger.com/").unwrap();
    let base = super::website_markdown::page_url(page);
    let target = base.join(href).ok()?;
    if target.origin() != site.origin() || href.starts_with('#') {
        return None;
    }
    let path = target.path().trim_start_matches('/');
    let path = if path.is_empty() || path.ends_with('/') {
        format!("{path}index.html")
    } else if Path::new(path).extension().is_some() {
        path.to_string()
    } else {
        format!("{path}.html")
    };
    Some(repository().join("docs/website").join(path))
}

/// The `href` of every link and stylesheet in `html`.
fn hrefs(html: &str) -> Vec<&str> {
    html.split("href=\"")
        .skip(1)
        .map(|rest| &rest[..rest.find('"').unwrap()])
        .collect()
}

/// Every link from one page of the site to another is bare (`agents`,
/// `./compare/nomad`, `./compare/`), never `NAME.html`, and lands on a page
/// that exists. Assets (`style.css`, `agents.md`) keep their extension.
#[test]
fn every_link_between_pages_is_bare_and_lands() {
    let mut checked = 0;
    for page in super::website_markdown::pages() {
        let html = read(&format!("docs/website/{page}"));
        for href in hrefs(&html) {
            let href = href.replace("&amp;", "&");
            let Some(file) = published_file(&page, &href) else {
                continue;
            };
            let path = href.split(['#', '?']).next().unwrap_or_default();
            assert!(
                !path.ends_with(".html"),
                "{page} links {href}; link the bare page instead"
            );
            assert!(file.is_file(), "{page} links {href}, which isn't there");
            checked += 1;
        }
    }
    assert!(checked > 100, "too few links checked: {checked}");
}

#[test]
fn published_file_maps_bare_links_to_their_html() {
    let site = repository().join("docs/website");
    assert_eq!(
        published_file("index.html", "agents#x"),
        Some(site.join("agents.html"))
    );
    assert_eq!(
        published_file("index.html", "./compare/"),
        Some(site.join("compare/index.html"))
    );
    assert_eq!(
        published_file("compare/nomad.html", "../"),
        Some(site.join("index.html"))
    );
    assert_eq!(
        published_file("compare/nomad.html", "./methodology"),
        Some(site.join("compare/methodology.html"))
    );
    assert_eq!(
        published_file("compare/nomad.html", "../style.css"),
        Some(site.join("style.css"))
    );
    assert_eq!(published_file("index.html", "#install"), None);
    assert_eq!(
        published_file("index.html", "https://github.com/reliaburger"),
        None
    );
}

/// `/agents` loads the site's stylesheet and copy script and nothing else.
#[test]
fn the_agents_page_loads_only_the_site_s_own_files() {
    let agents = read("docs/website/agents.html");
    assert_eq!(agents.matches("<script").count(), 1);
    assert!(agents.contains("<script src=\"assets/copy.js\" defer></script>"));
    assert_eq!(agents.matches("rel=\"stylesheet\"").count(), 1);
    assert!(agents.contains("<link rel=\"stylesheet\" href=\"style.css\">"));
    let css = read("docs/website/style.css");
    for rule in [
        ".agents-page",
        ".agents-install",
        ".install-button",
        ".agent-banner",
    ] {
        assert!(css.contains(rule), "style.css has no {rule} rule");
    }
}

const DISCUSSIONS: &str = "https://github.com/reliaburger/reliaburger/discussions";

/// Outside users get a place to ask and to say they tried it (#2555): the
/// homepage's contributing section and footer, the feedback page and the
/// README link GitHub Discussions, and each says that bugs go in issues.
#[test]
fn every_front_door_links_discussions_and_says_bugs_go_in_issues() {
    let homepage = read("docs/website/index.html");
    let contributing = &homepage[homepage.find("<section id=\"contributing\"").unwrap()..];
    let contributing = &contributing[..contributing.find("</section>").unwrap()];
    let footer = &homepage[homepage.find("<footer>").unwrap()..];
    let footer = &footer[..footer.find("</footer>").unwrap()];
    let feedback = read("docs/website/feedback/index.html");
    let readme = read("README.md");
    let readme = &readme[readme.find("## Contributing").unwrap()..];
    let readme = &readme[..readme.find("\n## ").unwrap()];
    for (place, text) in [
        ("the homepage's contributing section", contributing),
        ("the feedback page", feedback.as_str()),
        ("the README's contributing section", readme),
    ] {
        assert!(
            text.contains(DISCUSSIONS),
            "{place} doesn't link Discussions"
        );
        let words = normalise(&decode(&strip_tags(text)));
        assert!(
            words.contains("Questions") && words.contains("Discussions"),
            "{place} doesn't say questions go in Discussions"
        );
        assert!(
            words.contains("bug") && text.contains("/issues"),
            "{place} doesn't say bugs go in issues"
        );
    }
    assert!(
        footer.contains(&format!("href=\"{DISCUSSIONS}\"")),
        "the footer doesn't link Discussions"
    );
}

const ONE_POINT_OH: &str = "https://github.com/reliaburger/reliaburger/blob/main/docs/1.0.md";

/// `docs/1.0.md` says what 1.0.0 requires (#2554). Each criterion links an
/// issue or a milestone, so its state can be checked.
/// The homepage's status box, the README's status line and the roadmap link
/// it.
#[test]
fn the_1_0_page_links_an_issue_for_every_criterion_and_the_front_doors_link_it() {
    let page = read("docs/1.0.md");
    let criteria: Vec<&str> = page.split("\n## ").skip(1).collect();
    assert!(criteria.len() >= 7, "only {} criteria", criteria.len());
    for criterion in criteria {
        let title = criterion.lines().next().unwrap();
        if title.starts_with("Sponsor") {
            continue;
        }
        assert!(
            criterion.contains("github.com/reliaburger/reliaburger/issues/")
                || criterion.contains("github.com/reliaburger/reliaburger/milestone/"),
            "the criterion {title:?} links no issue or milestone"
        );
    }
    let homepage = read("docs/website/index.html");
    let status = &homepage[homepage.find("aria-label=\"Project status\"").unwrap()..];
    let status = &status[..status.find("</aside>").unwrap()];
    assert!(
        status.contains(ONE_POINT_OH),
        "the status box doesn't link the 1.0 page"
    );
    let readme = read("README.md");
    let status_line = readme
        .lines()
        .find(|l| l.starts_with("**Status:**"))
        .unwrap();
    assert!(
        status_line.contains("docs/1.0.md"),
        "the README's status line doesn't link it"
    );
    assert!(
        read("docs/roadmap.md").contains("(1.0.md)"),
        "the roadmap doesn't link it"
    );
}
