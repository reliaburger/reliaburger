//! `relish apply --build`: build a manifest's images, then apply it, in one
//! command with one answer.
//!
//! It runs the `[build.*]` sections as `relish build` does, applies the same
//! manifest as `relish apply` does and, with `--wait`, waits as `relish
//! apply --wait` does: the code is theirs, and all three stages go through
//! one client, so they reach one cluster. What this module adds is the order
//! and the answer. A build that fails stops before the apply, so the
//! cluster's desired state stays as it was, and a token that may not apply is
//! refused before its build starts. The answer says which stage was reached,
//! how long each took and what failed first.

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::path::Path;
use std::time::Duration;

use schemars::JsonSchema;
use serde::Serialize;
use tokio::time::Instant;

use super::agent::budget::add_untrusted_notice;
use super::agent::envelope::{BuildInfo, CommandName, Envelope, NextStep};
use super::agent::lease::lease_error;
use super::agent::untrusted::{DEFAULT_LINE_BYTES_MAX, Origin, Untrusted, carries_untrusted};
use super::apply_wait::{self, Applied, ApplyWaitData, JobLine, default_namespace};
use super::client::BunClient;
use super::commands::{BUILD_WAIT, BuildReport, BuildRun, BuiltImage, context_path};
use super::manifest::ManifestSource;
use super::output::progress;
use super::{CommandOutcome, OutputFormat, RelishError};
use crate::config::Config;
use crate::config::fingerprint::app_resource_key;

/// How many images, and apps with a new digest, an answer lists one by one;
/// `image_count` and `rolling_out_count` count them all.
const LISTED: usize = 20;

/// How much of the end of a failed build's output an answer carries: this
/// many lines, and about this many bytes. A node sends 40 lines and 4 KiB at
/// most; these hold for any node.
const OUTPUT_LINES: usize = 50;
const OUTPUT_BYTES: usize = 8 * 1024;

/// The stages of `relish apply --build`, in order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum Stage {
    /// Building and pushing the `[build.*]` sections' images.
    Build,
    /// Applying the manifest.
    Apply,
    /// Waiting for the apps to run, with `--wait`.
    Wait,
}

impl std::fmt::Display for Stage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Stage::Build => "build",
            Stage::Apply => "apply",
            Stage::Wait => "wait",
        })
    }
}

/// How long one stage took.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
pub struct StageTime {
    /// The stage.
    pub stage: Stage,
    /// How long it took, in milliseconds, whether it succeeded or not.
    pub took_ms: u64,
}

/// What went wrong first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct StageFailure {
    /// The stage it went wrong in.
    pub stage: Stage,
    /// What failed, in one line: the `[build.NAME]` section, the apply's
    /// refusal, or the first app that isn't ready and why.
    pub what: String,
    /// The last of what a failed build printed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output: Option<Untrusted>,
}

/// An app whose image moved to another digest, so the apply rolls it out.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct NewDigest {
    /// The app.
    pub app: String,
    /// Its namespace.
    pub namespace: String,
    /// The image as the file names it.
    pub image: String,
    /// The digest the app had before this apply.
    pub was: String,
    /// The digest it has now.
    pub now: String,
}

impl std::fmt::Display for NewDigest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}: {} has a new digest, so the app rolls out: {} (was {})",
            apply_wait::label(&self.namespace, &self.app),
            self.image,
            self.now,
            self.was
        )
    }
}

/// How far `relish apply --build` got.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct Stages {
    /// The stage it reached: the one that failed, or the last one.
    pub reached: Stage,
    /// Each stage that ran, in order.
    pub took: Vec<StageTime>,
    /// How many images it built and pushed.
    pub image_count: usize,
    /// The first 20 of them.
    pub images: Vec<BuiltImage>,
    /// How many apps that were already applied were seen to have a new
    /// digest, and so roll out. A build of unchanged content makes a new
    /// digest too. Zero doesn't prove that nothing rolls out: this compares
    /// a look before the apply with one after, and either can fail or come
    /// too early.
    pub rolling_out_count: usize,
    /// The first 20 of them.
    pub rolling_out: Vec<NewDigest>,
    /// What went wrong first; absent when nothing did.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_failure: Option<StageFailure>,
}

impl Stages {
    fn starting() -> Self {
        Stages {
            reached: Stage::Build,
            took: Vec::new(),
            image_count: 0,
            images: Vec::new(),
            rolling_out_count: 0,
            rolling_out: Vec::new(),
            first_failure: None,
        }
    }

    /// Record that `stage` ran from `started` until now.
    fn ran(&mut self, stage: Stage, started: Instant) {
        self.reached = stage;
        self.took.push(StageTime {
            stage,
            took_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        });
    }

    fn failed(&mut self, what: String, output: Option<Untrusted>) {
        self.first_failure = Some(StageFailure {
            stage: self.reached,
            what,
            output,
        });
    }
}

/// `data` for `relish apply --build -o json` without `--wait`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct AppliedData {
    /// What the node answered to the apply.
    pub applied: Applied,
    /// The jobs in the file. Applying submits them; `relish jobs` follows
    /// their runs.
    pub jobs: Vec<JobLine>,
    /// What was built and applied, and how long each took.
    pub stages: Stages,
}

/// `data` for `relish apply -o json` with `--wait`, `--build` or both.
// `untagged`: serde writes the variant's own fields, with nothing naming it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(untagged)]
pub enum ApplyData {
    /// With `--wait`.
    Waited(ApplyWaitData),
    /// With `--build` and no `--wait`.
    Applied(AppliedData),
}

/// Why `relish apply --build` stopped: a refusal, a build that failed, or an
/// apply that failed. After a server error or a lost connection the cluster
/// may have taken the apply all the same.
#[derive(Debug)]
pub struct Stopped {
    /// What stopped it.
    pub error: RelishError,
    /// How far it got; `None` when it was refused before the first build.
    pub stages: Option<Box<Stages>>,
}

impl From<RelishError> for Stopped {
    fn from(error: RelishError) -> Self {
        Stopped {
            error,
            stages: None,
        }
    }
}

/// How `--wait` waits.
#[derive(Debug, Clone, Copy)]
pub struct Wait {
    /// How long; `None` outlives the slowest app's rollout.
    pub timeout: Option<Duration>,
    /// How often it looks.
    pub poll: Duration,
}

/// The manifest with its `[build.*]` sections checked, and the directory
/// their contexts start from.
async fn load(source: &ManifestSource) -> Result<(Config, &Path), RelishError> {
    let refused = |reason: String| RelishError::InvalidArgument {
        argument: "--build".to_string(),
        reason,
    };
    let ManifestSource::File(path) = source else {
        return Err(refused(
            "it builds from files beside the manifest, so the manifest must be a local file, \
             not a URL or standard input"
                .to_string(),
        ));
    };
    let config = super::commands::load_manifest(source).await?;
    if config.build.is_empty() {
        return Err(refused(format!(
            "{} has no [build.NAME] section, so there's nothing to build; add one, or leave \
             --build out",
            path.display()
        )));
    }
    let directory = path.parent().unwrap_or(Path::new("."));
    for (name, spec) in &config.build {
        crate::pickle::build::validate_build(spec)
            .map_err(|error| refused(format!("[build.{name}]: {error}")))?;
        let context = context_path(directory, spec);
        if !context.is_dir() {
            return Err(refused(format!(
                "[build.{name}]: the context {} isn't a directory",
                context.display()
            )));
        }
    }
    Ok((config, directory))
}

/// Build, apply and, with `wait`, wait, all through `client`. A manifest
/// that was applied is an answer, ready or not; anything that stops before
/// that is [`Stopped`].
pub async fn build_and_apply(
    source: &ManifestSource,
    output: OutputFormat,
    wait: Option<Wait>,
    client: &BunClient,
) -> Result<ApplyData, Stopped> {
    let (config, directory) = load(source).await?;
    client.health().await?;
    client.check_may_apply().await?;

    let mut stages = Stages::starting();
    let mut report = BuildReport { images: Vec::new() };
    let started = Instant::now();
    let built = BuildRun {
        client,
        builds: &config.build,
        directory,
        registry_port: None,
        timeout: BUILD_WAIT,
    }
    .build_all(&mut report, |line| progress(output, line))
    .await;
    stages.ran(Stage::Build, started);
    stages.image_count = report.images.len();
    stages.images = report.images;
    stages.images.truncate(LISTED);
    if let Err(error) = built {
        // Each image is listed once it's pushed, so the count is the index
        // of the section that failed.
        let name = config.build.keys().nth(stages.image_count);
        return Err(build_stopped(
            name.map_or("", String::as_str),
            error,
            stages,
        ));
    }

    let before = bound_images(&config, client).await;
    let started = Instant::now();
    let applied = apply_wait::submit(&config, client).await;
    stages.ran(Stage::Apply, started);
    let applied = match applied {
        Ok(applied) => applied,
        Err(error) => {
            // The agent's wording: a lease's purpose is someone else's text,
            // and stays out of it.
            stages.failed(lease_error(&error).message, None);
            return Err(Stopped {
                error,
                stages: Some(Box::new(stages)),
            });
        }
    };
    let rolling_out = new_digests(before, bound_images(&config, client).await);
    for app in &rolling_out {
        progress(output, app);
    }
    stages.rolling_out_count = rolling_out.len();
    stages.rolling_out = rolling_out;
    stages.rolling_out.truncate(LISTED);
    let Some(wait) = wait else {
        return Ok(ApplyData::Applied(AppliedData {
            applied,
            jobs: apply_wait::job_lines(&config),
            stages,
        }));
    };

    let started = Instant::now();
    let mut data =
        apply_wait::wait_for(&config, applied, output, wait.timeout, wait.poll, client).await;
    stages.ran(Stage::Wait, started);
    if let Some(app) = data.apps.iter().find(|app| !app.ready) {
        stages.failed(apply_wait::why_not_ready(app), None);
    }
    data.stages = Some(stages);
    Ok(ApplyData::Waited(data))
}

/// Each app of `config` that the cluster holds, by namespace and name, with
/// its image and the digest that's bound to. Empty when the cluster doesn't
/// say: then nothing is claimed about a rollout, and the apply still stands.
async fn bound_images(
    config: &Config,
    client: &BunClient,
) -> BTreeMap<(String, String), (String, String)> {
    let held: HashMap<String, String> = client
        .current_resources()
        .await
        .unwrap_or_default()
        .into_iter()
        .filter_map(|row| Some((row.resource, row.image?)))
        .collect();
    config
        .app
        .iter()
        .filter_map(|(name, app)| {
            let namespace = app.namespace.clone().unwrap_or_else(default_namespace);
            let image = held.get(&app_resource_key(name, &namespace))?;
            let (image, digest) = image.split_once('@')?;
            Some((
                (namespace, name.clone()),
                (image.to_string(), digest.to_string()),
            ))
        })
        .collect()
}

/// The apps in both whose digest changed.
fn new_digests(
    mut before: BTreeMap<(String, String), (String, String)>,
    after: BTreeMap<(String, String), (String, String)>,
) -> Vec<NewDigest> {
    after
        .into_iter()
        .filter_map(|((namespace, app), (image, now))| {
            let (_, was) = before.remove(&(namespace.clone(), app.clone()))?;
            (was != now).then_some(NewDigest {
                app,
                namespace,
                image,
                was,
                now,
            })
        })
        .collect()
}

/// The build of `[build.NAME]` ended with `error`. What Buildah printed is
/// taken out of the error and kept as untrusted text, cleaned and bounded.
fn build_stopped(name: &str, error: RelishError, mut stages: Stages) -> Stopped {
    let error = match error {
        RelishError::BuildFailed { reason } => {
            let lines: Vec<&str> = reason.lines().collect();
            let mut bytes = 0;
            let fitting = lines
                .iter()
                .rev()
                .take(OUTPUT_LINES)
                .take_while(|line| {
                    bytes += line.len().min(DEFAULT_LINE_BYTES_MAX);
                    bytes <= OUTPUT_BYTES
                })
                .count();
            let last = &lines[lines.len() - fitting..];
            let kept = Untrusted::new(Origin::BuildOutput, last);
            let kept = if fitting < lines.len() {
                kept.mark_truncated()
            } else {
                kept
            };
            let reason = kept.lines().join("\n");
            stages.failed(format!("[build.{name}] failed"), Some(kept));
            RelishError::BuildFailed { reason }
        }
        error => {
            stages.failed(
                format!("[build.{name}]: {}", lease_error(&error).message),
                None,
            );
            error
        }
    };
    Stopped {
        error,
        stages: Some(Box::new(stages)),
    }
}

/// `took build 12s, apply 1s, wait 4s`.
fn render_times(stages: &Stages) -> String {
    let times: Vec<String> = stages
        .took
        .iter()
        .map(|time| {
            let took = Duration::from_millis(time.took_ms);
            format!("{} {}", time.stage, apply_wait::human_duration(took))
        })
        .collect();
    format!("took {}", times.join(", "))
}

/// The closing lines for people.
fn render(data: &ApplyData) -> String {
    match data {
        ApplyData::Waited(data) => {
            let mut out = apply_wait::render(data);
            if let Some(stages) = &data.stages {
                let _ = writeln!(out, "{}", render_times(stages));
            }
            out
        }
        ApplyData::Applied(data) => format!(
            "{}\n{}\n",
            super::commands::apply_summary(data.applied.created, &data.applied.instances),
            render_times(&data.stages)
        ),
    }
}

/// What people read before the error itself.
fn render_stopped(stages: &Stages) -> String {
    let what = stages
        .first_failure
        .as_ref()
        .map_or("", |failure| failure.what.as_str());
    let outcome = match stages.reached {
        Stage::Build => format!("stopped at {what}: nothing was applied"),
        Stage::Apply | Stage::Wait => format!(
            "{} image(s) built and pushed, but the apply failed",
            stages.image_count
        ),
    };
    format!("{outcome}\n{}\n", render_times(stages))
}

/// The JSON answer for `data`.
fn answer(data: ApplyData) -> Result<serde_json::Value, RelishError> {
    match data {
        ApplyData::Waited(data) => apply_wait::answer(data),
        ApplyData::Applied(data) => {
            let envelope = Envelope::answered(CommandName::Apply, BuildInfo::current(), data)
                .with_next(NextStep {
                    run: "relish apps".to_string(),
                    why: "whether the apps run what was applied; --wait waits for that".to_string(),
                    read_only: true,
                });
            serde_json::to_value(envelope).map_err(RelishError::SerialiseJson)
        }
    }
}

/// The JSON answer for `stopped`, and the exit code.
fn failure(stopped: Stopped) -> Result<(serde_json::Value, u8), RelishError> {
    let mut error = lease_error(&stopped.error);
    if let (RelishError::BuildFailed { .. }, Some(stages)) = (&stopped.error, &stopped.stages)
        && let Some(first) = &stages.first_failure
    {
        // Without what the build printed: that's in `output`, as untrusted.
        error.message = format!(
            "{}; nothing was applied. `stages.first_failure.output` is the last of what it \
             printed",
            first.what
        );
    }
    error.stages = stopped.stages;
    let envelope: Envelope<()> = Envelope::failed(CommandName::Apply, BuildInfo::current(), error);
    let exit = envelope.exit_status().code();
    let value = serde_json::to_value(envelope).map_err(RelishError::SerialiseJson)?;
    let value = if value
        .pointer("/error/stages")
        .is_some_and(carries_untrusted)
    {
        add_untrusted_notice(value)
    } else {
        value
    };
    Ok((value, exit))
}

/// Run `relish apply --build` against the configured endpoint.
pub async fn run(
    source: &ManifestSource,
    output: OutputFormat,
    break_lease: bool,
    wait: Option<Option<Duration>>,
) -> Result<CommandOutcome, RelishError> {
    let client = BunClient::default_local().breaking_leases(break_lease);
    let wait = wait.map(|timeout| Wait {
        timeout,
        poll: apply_wait::POLL_INTERVAL,
    });
    match build_and_apply(source, output, wait, &client).await {
        Ok(data) => {
            let exit = match &data {
                ApplyData::Waited(data) => apply_wait::exit_code(data),
                ApplyData::Applied(_) => 0,
            };
            match output {
                OutputFormat::Human => print!("{}", render(&data)),
                _ => apply_wait::print_structured(&answer(data)?, output)?,
            }
            Ok(CommandOutcome::Exited(exit))
        }
        Err(stopped) if output == OutputFormat::Human => {
            if let Some(stages) = &stopped.stages {
                eprint!("{}", render_stopped(stages));
            }
            Err(stopped.error)
        }
        Err(stopped) => {
            let (value, exit) = failure(stopped)?;
            apply_wait::print_structured(&value, output)?;
            Ok(CommandOutcome::Exited(exit))
        }
    }
}

/// One build `--dry-run` would do.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct PlannedBuild {
    /// The `[build.NAME]` section.
    name: String,
    context: String,
    dockerfile: String,
    destination: String,
    /// The platforms the config names; empty when the cluster chooses.
    platforms: Vec<String>,
}

/// What `relish apply --build --dry-run` would do: the images it would
/// build, then what applying would change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct BuildPlan {
    would_build: Vec<PlannedBuild>,
    #[serde(flatten)]
    plan: super::plan::ApplyPlan,
}

impl std::fmt::Display for BuildPlan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for build in &self.would_build {
            writeln!(
                f,
                "would build [build.{}] from {} ({}), for {}, as {}",
                build.name,
                build.context,
                build.dockerfile,
                if build.platforms.is_empty() {
                    "the architectures of the cluster's nodes".to_string()
                } else {
                    build.platforms.join(", ")
                },
                build.destination
            )?;
        }
        write!(f, "\n{}", self.plan)
    }
}

async fn plan(source: &ManifestSource, client: &BunClient) -> Result<BuildPlan, RelishError> {
    let (config, directory) = load(source).await?;
    let would_build = config
        .build
        .iter()
        .map(|(name, spec)| PlannedBuild {
            name: name.clone(),
            context: context_path(directory, spec).display().to_string(),
            dockerfile: spec.dockerfile.clone(),
            destination: spec.destination.clone(),
            platforms: spec.platform.clone(),
        })
        .collect();
    Ok(BuildPlan {
        would_build,
        plan: super::commands::live_plan(&config, client).await?,
    })
}

/// Run `relish apply --build --dry-run`: it builds and applies nothing.
pub async fn dry_run(source: &ManifestSource, output: OutputFormat) -> Result<(), RelishError> {
    let plan = plan(source, &BunClient::default_local()).await?;
    println!("{}", super::output::format_output(&plan, output)?);
    if output == OutputFormat::Human {
        println!("\n(dry run — nothing built or deployed)");
    }
    Ok(())
}

#[cfg(test)]
mod tests;
