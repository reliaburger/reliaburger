//! `relish os`: the appliance OS across the cluster (W6). What each node
//! runs, the newest release, the rollout the leader runs to move the
//! fleet to a version (`crate::os::rollout`), and where each node sends its
//! boot logs (`crate::os::netlog`).

use std::fmt;
use std::path::Path;
use std::time::Duration;

use serde::Serialize;

use crate::appliance::settings::ApplianceSettings;
use crate::os::netlog::NetlogTarget;
use crate::os::rollout::{OsNodePhase, OsRollout, OsRolloutPhase, OsUpdateState};
use crate::relish::RelishError;
use crate::relish::client::BunClient;
use crate::relish::image::ChannelTrust;
use crate::relish::output::{OutputFormat, print_output, progress};

/// One node's OS, as `relish os list` shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NodeOs {
    pub node_id: String,
    /// `None` if the node isn't an appliance or didn't answer.
    pub version: Option<String>,
    pub update: OsUpdateState,
}

/// The newest release the channel names, checked against `trust`: the
/// release keys, or a lab build's key given with `--key`.
pub async fn newest(channel_url: &str, trust: &ChannelTrust) -> Result<String, RelishError> {
    if let Some(warning) = trust.warning() {
        eprintln!("relish os: {warning}");
    }
    let client =
        super::image::download_client(super::image::CONNECT_TIMEOUT, super::image::IDLE_TIMEOUT)?;
    let channel = super::image::fetch(&client, channel_url).await?;
    let signature = super::image::fetch(&client, &format!("{channel_url}.sig")).await?;
    Ok(trust.verify(&channel, &signature)?.version)
}

/// Ask every node what it runs.
pub async fn node_versions(client: &BunClient) -> Result<Vec<NodeOs>, RelishError> {
    let mut nodes = Vec::new();
    for node in client.nodes().await? {
        let answer = match client.for_node(&node) {
            Ok(node_client) => node_client.version_json().await.ok(),
            Err(_) => None,
        };
        let probe = answer
            .as_ref()
            .map(|value| crate::os::rollout::probe_from_version(value, true));
        nodes.push(NodeOs {
            node_id: node.node_id,
            version: probe.as_ref().and_then(|p| p.os_version.clone()),
            update: probe.map(|p| p.update).unwrap_or_default(),
        });
    }
    nodes.sort_by(|a, b| a.node_id.cmp(&b.node_id));
    Ok(nodes)
}

/// The `relish os list` table.
pub fn render_list(newest: Option<&str>, nodes: &[NodeOs]) -> String {
    let mut out = match newest {
        Some(version) => format!("Newest OS release: {version}\n\n"),
        None => "Newest OS release: unknown (the channel couldn't be read)\n\n".to_string(),
    };
    out.push_str(&format!("{:<20} {:<12} {}\n", "NODE", "OS", "NOTE"));
    for node in nodes {
        let note = match (&node.update, &node.version) {
            (OsUpdateState::Staging { target }, _) => format!("staging {target}"),
            (OsUpdateState::Rebooting { target }, _) => format!("rebooting into {target}"),
            (OsUpdateState::Failed { target, reason }, _) => {
                format!("update to {target} failed: {reason}")
            }
            (OsUpdateState::Unreadable { file, reason }, _) => {
                format!("can't read its saved update state: {file}: {reason}")
            }
            (OsUpdateState::Unknown, _) => {
                "reports an update state this relish doesn't know".to_string()
            }
            (_, None) => "not an appliance, or not answering".to_string(),
            (_, Some(version)) if Some(version.as_str()) != newest && newest.is_some() => {
                "update available".to_string()
            }
            _ => String::new(),
        };
        out.push_str(
            format!(
                "{:<20} {:<12} {note}",
                node.node_id,
                node.version.as_deref().unwrap_or("-")
            )
            .trim_end(),
        );
        out.push('\n');
    }
    out
}

/// What `relish os list` answers: the newest release and each node.
#[derive(Debug, Clone, Serialize)]
pub struct OsList {
    /// `None` if the channel couldn't be read.
    pub newest: Option<String>,
    pub nodes: Vec<NodeOs>,
}

impl fmt::Display for OsList {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&render_list(self.newest.as_deref(), &self.nodes))
    }
}

/// One rollout as `relish os upgrade` and `resume` answer it: the
/// rollout's own record as data, the table for people.
#[derive(Debug, Clone, Serialize)]
#[serde(transparent)]
pub struct RolloutReport(pub OsRollout);

impl fmt::Display for RolloutReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&render_rollout(&self.0))
    }
}

/// What `relish os status` answers: the rollout in progress, and the last
/// one that finished.
#[derive(Debug, Clone, Serialize)]
pub struct OsStatus {
    pub active: Option<OsRollout>,
    pub last: Option<OsRollout>,
}

impl fmt::Display for OsStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match (&self.active, &self.last) {
            (Some(rollout), _) => f.write_str(&render_rollout(rollout)),
            (None, Some(last)) => {
                writeln!(f, "No OS rollout in progress. The last one:\n")?;
                f.write_str(&render_rollout(last))
            }
            (None, None) => writeln!(f, "No OS rollout in progress, and none has run."),
        }
    }
}

/// What `relish os abort` answers: the rollout it stopped.
#[derive(Debug, Clone, Serialize)]
pub struct Aborted {
    pub aborted: String,
}

impl fmt::Display for Aborted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "Aborted OS rollout {}. Nodes keep the version they're on.",
            self.aborted
        )
    }
}

/// A rollout, as `relish os status` shows it.
pub fn render_rollout(rollout: &OsRollout) -> String {
    let phase = match &rollout.phase {
        OsRolloutPhase::Running => "running".to_string(),
        OsRolloutPhase::Paused { reason } => format!(
            "paused: {reason}\n  `relish os resume` retries that node, or gives a stalled drain more \
             time; `relish os abort` stops"
        ),
        OsRolloutPhase::Completed => "complete".to_string(),
        OsRolloutPhase::Aborted { reason } => format!("aborted: {reason}"),
    };
    let mut out = format!(
        "OS rollout {} to {}: {phase}\n\n{:<20} {:<8} {:<12} {}\n",
        rollout.rollout_id, rollout.target, "NODE", "ROLE", "FROM", "PHASE"
    );
    for node in &rollout.nodes {
        let phase = match &node.phase {
            OsNodePhase::Pending => "waiting".to_string(),
            OsNodePhase::Draining => {
                format!("draining (relish drain status {})", node.node_id)
            }
            OsNodePhase::DrainStalled { .. } => format!(
                "drain stalled, still cordoned (relish drain status {})",
                node.node_id
            ),
            OsNodePhase::Updating => "updating".to_string(),
            OsNodePhase::Done => "done".to_string(),
            OsNodePhase::Skipped => "on the target already".to_string(),
            OsNodePhase::Failed { reason } => format!("failed: {reason}"),
        };
        out.push_str(&format!(
            "{:<20} {:<8} {:<12} {phase}\n",
            node.node_id,
            if node.council { "council" } else { "worker" },
            node.from_version
        ));
    }
    out
}

/// `relish os list`.
pub async fn list(
    channel_url: &str,
    trust: &ChannelTrust,
    output: OutputFormat,
) -> Result<(), RelishError> {
    let newest = match newest(channel_url, trust).await {
        Ok(version) => Some(version),
        Err(error) => {
            eprintln!("warning: {error}");
            None
        }
    };
    let nodes = node_versions(&BunClient::default_local()).await?;
    print_output(&OsList { newest, nodes }, output)
}

/// `relish os upgrade [VERSION]`: the newest release unless named.
///
/// Before the leader hears of it, relish checks that the bun inside the
/// image speaks the cluster's formats (#2566), from the release's signed
/// `SHA256SUMS` checked against `trust`. The nodes check the same against
/// their own image's key before they stage anything.
pub async fn upgrade(
    version: Option<String>,
    channel_url: &str,
    trust: &ChannelTrust,
    allow_downgrade: bool,
    output: OutputFormat,
) -> Result<(), RelishError> {
    let client = BunClient::default_local();
    let rollout = upgrade_with(&client, version, channel_url, trust, allow_downgrade).await?;
    print_output(&RolloutReport(rollout), output)?;
    progress(output, "\nFollow it with `relish os status`.");
    Ok(())
}

/// [`upgrade`] against `client`: check the formats, then start the rollout.
async fn upgrade_with(
    client: &BunClient,
    version: Option<String>,
    channel_url: &str,
    trust: &ChannelTrust,
    allow_downgrade: bool,
) -> Result<OsRollout, RelishError> {
    let version = match version {
        Some(version) => version,
        None => newest(channel_url, trust).await?,
    };
    check_formats(client, channel_url, &version, trust).await?;
    let answer = client
        .os_rollout_start(&version, channel_url, allow_downgrade)
        .await?;
    serde_json::from_value(answer).map_err(|e| failed(&format!("the answer: {e}")))
}

/// The longest the format check may take, cluster reads and release
/// downloads together. Each download has its own connect and idle timeouts,
/// but a host that drips a byte at a time would pass both for ever.
const FORMAT_CHECK_TIMEOUT: Duration = Duration::from_secs(120);

/// The largest release file the format check reads: its `SHA256SUMS`, their
/// signature and the formats file are each a few hundred bytes.
const RELEASE_FILE_LIMIT: usize = 1024 * 1024;

/// How many times to ask the cluster for its upgrade state when it answers
/// 503 for a reason other than having no council (a leader election, say),
/// and how long to wait between.
const CLUSTER_ATTEMPTS: usize = 3;
const CLUSTER_RETRY_DELAY: Duration = Duration::from_secs(1);

/// Refuse OS `version` unless the bun in its build for every architecture
/// the cluster runs speaks the cluster's formats, as the connected node
/// reports them. A release that doesn't say is refused too, and so is a
/// check that takes longer than [`FORMAT_CHECK_TIMEOUT`].
async fn check_formats(
    client: &BunClient,
    channel_url: &str,
    version: &str,
    trust: &ChannelTrust,
) -> Result<(), RelishError> {
    check_formats_within(client, channel_url, version, trust, FORMAT_CHECK_TIMEOUT).await
}

/// [`check_formats`], giving up after `deadline`.
async fn check_formats_within(
    client: &BunClient,
    channel_url: &str,
    version: &str,
    trust: &ChannelTrust,
    deadline: Duration,
) -> Result<(), RelishError> {
    tokio::time::timeout(
        deadline,
        checked_formats(client, channel_url, version, trust),
    )
    .await
    .map_err(|_| {
        RelishError::FormatFailed(format!(
            "the check of OS {version}'s formats got no answer in {deadline:?}"
        ))
    })?
}

/// The cluster's topology, asked again after a 503 that isn't "no council".
async fn cluster_topology(client: &BunClient) -> Result<super::upgrade::Topology, RelishError> {
    let mut attempt = 1;
    loop {
        match super::upgrade::topology(client.upgrade_cluster().await) {
            Err(RelishError::ApiError { status: 503, .. }) if attempt < CLUSTER_ATTEMPTS => {
                attempt += 1;
                tokio::time::sleep(CLUSTER_RETRY_DELAY).await;
            }
            answer => return answer,
        }
    }
}

async fn checked_formats(
    client: &BunClient,
    channel_url: &str,
    version: &str,
    trust: &ChannelTrust,
) -> Result<(), RelishError> {
    let running = client.version().await?.compatibility;
    let topology = cluster_topology(client).await?;
    let architectures: std::collections::BTreeSet<String> =
        super::upgrade::node_platforms(client, &topology)
            .await?
            .into_iter()
            .map(|node| match node.platform.rsplit_once('-') {
                Some((_, arch)) => arch.to_string(),
                None => node.platform,
            })
            .collect();
    let http =
        super::image::download_client(super::image::CONNECT_TIMEOUT, super::image::IDLE_TIMEOUT)?;
    for arch in &architectures {
        let image = image_formats(&http, channel_url, version, arch, trust).await?;
        if let Some(refusal) = crate::os::format_refusal(version, running, image) {
            // As `relish upgrade` reports a format change.
            return Err(RelishError::FormatFailed(refusal));
        }
    }
    Ok(())
}

/// The formats the bun in OS `version`'s `arch` build speaks, from the
/// formats file its signed `SHA256SUMS` lists, or `None` if it lists none.
async fn image_formats(
    http: &reqwest::Client,
    channel_url: &str,
    version: &str,
    arch: &str,
    trust: &ChannelTrust,
) -> Result<Option<crate::compatibility::Compatibility>, RelishError> {
    use super::image::asset_url;
    let fetch = async |http: &reqwest::Client, url: &str| {
        super::image::fetch_capped(http, url, RELEASE_FILE_LIMIT).await
    };
    let tag = format!("os-{version}-{arch}");
    let sums_name = format!("reliaburger-os_{version}.SHA256SUMS");
    let sums = fetch(http, &asset_url(channel_url, &tag, &sums_name)?).await?;
    let signature = fetch(
        http,
        &asset_url(channel_url, &tag, &format!("{sums_name}.sig"))?,
    )
    .await?;
    let entries = trust.verify_sums(&sums_name, &sums, &signature)?;
    let name = crate::os::formats_file(version);
    if !entries.iter().any(|entry| entry.name == name) {
        return Ok(None);
    }
    let bytes = fetch(http, &asset_url(channel_url, &tag, &name)?).await?;
    crate::os::check_asset(
        &entries,
        &sums_name,
        &name,
        &crate::upgrade::signing::sha256_hex(&bytes),
    )
    .map_err(|e| failed(&e.to_string()))?;
    crate::os::image_formats(&bytes)
        .map(Some)
        .map_err(|e| failed(&e.to_string()))
}

/// `relish os status`.
pub async fn status(output: OutputFormat) -> Result<(), RelishError> {
    let answer = BunClient::default_local().os_rollout().await?;
    let active: Option<OsRollout> = serde_json::from_value(answer["active"].clone())
        .map_err(|e| failed(&format!("the answer: {e}")))?;
    let history: Vec<OsRollout> =
        serde_json::from_value(answer["history"].clone()).unwrap_or_default();
    print_output(
        &OsStatus {
            active,
            last: history.into_iter().last(),
        },
        output,
    )
}

/// `relish os resume`.
pub async fn resume(skip_drain: Option<&str>, output: OutputFormat) -> Result<(), RelishError> {
    let answer = BunClient::default_local()
        .os_rollout_resume(skip_drain)
        .await?;
    let rollout: OsRollout =
        serde_json::from_value(answer).map_err(|e| failed(&format!("the answer: {e}")))?;
    print_output(&RolloutReport(rollout), output)
}

/// `relish os abort`.
pub async fn abort(output: OutputFormat) -> Result<(), RelishError> {
    let answer = BunClient::default_local().os_rollout_abort().await?;
    let aborted = answer["aborted"]
        .as_str()
        .ok_or_else(|| failed("the answer names no rollout"))?;
    print_output(
        &Aborted {
            aborted: aborted.to_string(),
        },
        output,
    )
}

/// What `relish os boot-logs` was asked to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum BootLogsRequest {
    /// Show where each node sends its boot logs.
    Show,
    /// Send them to `target` from now on.
    To { target: NetlogTarget },
    /// Stop sending them.
    Off,
}

impl BootLogsRequest {
    /// The request for `--to` and `--off`: neither shows.
    pub fn from_flags(to: Option<NetlogTarget>, off: bool) -> Self {
        match (to, off) {
            (Some(target), _) => Self::To { target },
            (None, true) => Self::Off,
            (None, false) => Self::Show,
        }
    }
}

/// Why a node with no `/v1/os/boot-logs` route can't answer.
const TOO_OLD: &str = "this node's bun predates relish os boot-logs (0.3.3); upgrade it first";

/// One node's boot logs, as it answered.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum BootLogState {
    /// They go to `target`. `warning` says why a change waits for the next
    /// boot.
    On {
        target: NetlogTarget,
        #[serde(skip_serializing_if = "Option::is_none")]
        warning: Option<String>,
    },
    /// They stay on the machine.
    Off {
        #[serde(skip_serializing_if = "Option::is_none")]
        warning: Option<String>,
    },
    /// The node runs bun on another OS: it has no ESP to keep the setting.
    NotAnAppliance,
    /// The node didn't answer, or couldn't do it.
    Failed { reason: String },
}

impl BootLogState {
    /// The state a node's answer to `GET` or `POST /v1/os/boot-logs` gives.
    pub fn from_answer(answer: Result<serde_json::Value, RelishError>) -> Self {
        let value = match answer {
            Ok(value) => value,
            Err(RelishError::ApiError { status: 409, body })
                if body.contains("isn't an appliance") =>
            {
                return Self::NotAnAppliance;
            }
            // A bun from before 0.3.3 has no such route, and answers a bare
            // 404 (#2323).
            Err(RelishError::ApiError { status: 404, .. }) => {
                return Self::Failed {
                    reason: TOO_OLD.to_string(),
                };
            }
            Err(error) => {
                return Self::Failed {
                    reason: error.to_string(),
                };
            }
        };
        let warning = value["warning"].as_str().map(str::to_string);
        match &value["target"] {
            serde_json::Value::Null => Self::Off { warning },
            target => match serde_json::from_value(target.clone()) {
                Ok(target) => Self::On { target, warning },
                Err(e) => Self::Failed {
                    reason: format!("the answer: {e}"),
                },
            },
        }
    }
}

/// One node in `relish os boot-logs`'s answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NodeBootLogs {
    pub node_id: String,
    #[serde(flatten)]
    pub state: BootLogState,
}

/// What `relish os boot-logs` answers: what it was asked, and each node.
#[derive(Debug, Clone, Serialize)]
pub struct BootLogsReport {
    pub request: BootLogsRequest,
    pub nodes: Vec<NodeBootLogs>,
}

impl BootLogsReport {
    /// Why the command fails after printing: a change that some node may
    /// not have made, or that no node could.
    pub fn failure(&self) -> Option<String> {
        if self.request == BootLogsRequest::Show {
            return None;
        }
        let failed: Vec<&str> = self
            .nodes
            .iter()
            .filter(|node| matches!(node.state, BootLogState::Failed { .. }))
            .map(|node| node.node_id.as_str())
            .collect();
        if !failed.is_empty() {
            // A node may have written the file and then lost the
            // connection, so its answer doesn't prove nothing changed.
            return Some(format!(
                "boot logs may not have changed on {}; run `relish os boot-logs` to check",
                failed.join(", ")
            ));
        }
        if self
            .nodes
            .iter()
            .all(|node| node.state == BootLogState::NotAnAppliance)
        {
            return Some("no node here is an appliance".to_string());
        }
        None
    }
}

impl fmt::Display for BootLogsReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.request {
            BootLogsRequest::Show => {}
            BootLogsRequest::To { target } => writeln!(
                f,
                "Boot logs go to {target} over UDP, in cleartext, from now on. \
                 `relish machines logs` on that machine shows them.\n"
            )?,
            BootLogsRequest::Off => writeln!(f, "Boot logs stay on each machine from now on.\n")?,
        }
        writeln!(f, "{:<20} BOOT LOGS", "NODE")?;
        for node in &self.nodes {
            let (shown, warning) = match &node.state {
                BootLogState::On { target, warning } => (format!("to {target}"), warning.as_ref()),
                BootLogState::Off { warning } => ("off".to_string(), warning.as_ref()),
                BootLogState::NotAnAppliance => ("not an appliance".to_string(), None),
                BootLogState::Failed { reason } => (format!("failed: {reason}"), None),
            };
            match warning {
                Some(warning) => writeln!(f, "{:<20} {shown} ({warning})", node.node_id)?,
                None => writeln!(f, "{:<20} {shown}", node.node_id)?,
            }
        }
        Ok(())
    }
}

/// `relish os boot-logs [--to <address>[:<port>] | --off] [--node <id>]…`:
/// show or change where each appliance sends its boot logs. Each node's
/// bun keeps the setting in `reliaburger/netlog.conf` on its ESP, which
/// every boot reads.
pub async fn boot_logs(
    request: BootLogsRequest,
    only: &[String],
    output: OutputFormat,
) -> Result<(), RelishError> {
    let client = BunClient::default_local();
    let mut nodes = client.nodes().await?;
    if let Some(missing) = only
        .iter()
        .find(|id| !nodes.iter().any(|node| &node.node_id == *id))
    {
        return Err(failed(&format!("no node {missing} in this cluster")));
    }
    if !only.is_empty() {
        nodes.retain(|node| only.contains(&node.node_id));
    }
    let mut answers = Vec::new();
    for node in nodes {
        let answer = match client.for_node(&node) {
            Ok(node_client) => match request {
                BootLogsRequest::Show => node_client.os_boot_logs().await,
                BootLogsRequest::To { target } => node_client.os_boot_logs_set(Some(target)).await,
                BootLogsRequest::Off => node_client.os_boot_logs_set(None).await,
            },
            Err(error) => Err(error),
        };
        answers.push(NodeBootLogs {
            node_id: node.node_id,
            state: BootLogState::from_answer(answer),
        });
    }
    answers.sort_by(|a, b| a.node_id.cmp(&b.node_id));
    let report = BootLogsReport {
        request,
        nodes: answers,
    };
    print_output(&report, output)?;
    match report.failure() {
        Some(reason) => Err(failed(&reason)),
        None => Ok(()),
    }
}

/// The cluster's `[appliance]` settings, as `relish os settings` shows them: the TOML section itself.
#[derive(Debug, Clone, Serialize)]
pub struct SettingsReport(pub ApplianceSettings);

impl fmt::Display for SettingsReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0.to_toml())?;
        if self.0.console_chaos {
            writeln!(
                f,
                "\nKill mode is on: a hit in a console's invaders game kills that instance."
            )
        } else {
            writeln!(
                f,
                "\nKill mode is off: a hit in a console's invaders game only pops the invader."
            )
        }
    }
}

/// `relish os settings`: the cluster's `[appliance]` settings (#2151).
pub async fn settings(output: OutputFormat) -> Result<(), RelishError> {
    let settings = BunClient::default_local().os_settings().await?;
    print_output(&SettingsReport(settings), output)
}

/// `relish os settings --set FILE`: replace the cluster's `[appliance]` settings with
/// the `[appliance]` section of `path` (cluster admin; audited).
pub async fn set_settings(path: &Path, output: OutputFormat) -> Result<(), RelishError> {
    let text = tokio::fs::read_to_string(path)
        .await
        .map_err(|e| failed(&format!("can't read {}: {e}", path.display())))?;
    let wanted = ApplianceSettings::from_toml(&text)
        .map_err(|e| failed(&format!("{}: {e}", path.display())))?;
    let settings = BunClient::default_local().os_settings_set(&wanted).await?;
    print_output(&SettingsReport(settings), output)
}

fn failed(message: &str) -> RelishError {
    RelishError::Os(message.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compatibility::Compatibility;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const VERSION: &str = "2026.48.0";

    /// A one-node bun API that speaks `formats` on x86_64 and counts the
    /// rollouts it's asked to start.
    async fn fake_node(formats: Compatibility) -> (BunClient, Arc<AtomicUsize>) {
        let started = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&started);
        let rollout = crate::os::rollout::plan(
            "os-1",
            VERSION,
            "http://example/os-channel/os-channel.json",
            "n1",
            vec![("n1".into(), "127.0.0.1:1".into(), true, "2026.47.0".into())],
            0,
        );
        let app = axum::Router::new()
            .route(
                "/v1/version",
                axum::routing::get(move || async move {
                    axum::Json(serde_json::json!({
                        "version": "v0.3.5",
                        "platform": "linux-x86_64",
                        "compatibility": formats,
                    }))
                }),
            )
            .route(
                "/v1/upgrade/cluster",
                axum::routing::get(|| async {
                    (
                        axum::http::StatusCode::SERVICE_UNAVAILABLE,
                        axum::Json(serde_json::json!({ "error": crate::upgrade::NO_COUNCIL })),
                    )
                }),
            )
            .route(
                "/v1/os/rollout/start",
                axum::routing::post(move || {
                    counter.fetch_add(1, Ordering::SeqCst);
                    let rollout = rollout.clone();
                    async move { (axum::http::StatusCode::ACCEPTED, axum::Json(rollout)) }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });
        (BunClient::new_with_token(&origin, None), started)
    }

    /// Serve OS release `VERSION` for x86_64 the way GitHub does, its
    /// `SHA256SUMS` signed with a fresh key, listing `formats` as the
    /// image bun's formats file when given. Returns the channel URL and
    /// the trust that key gives.
    async fn serve_release(formats: Option<&str>) -> (String, ChannelTrust) {
        serve_releases(&[("x86_64", formats.map(str::to_string))]).await
    }

    /// The files of OS release `VERSION`'s build, its `SHA256SUMS` signed
    /// with `pkcs8`, listing `formats` as its formats file when given.
    fn release_files(pkcs8: &[u8], formats: Option<&str>) -> Vec<(String, Vec<u8>)> {
        use base64::Engine as _;
        let mut files = vec![(format!("reliaburger-os_{VERSION}.efi"), b"uki".to_vec())];
        if let Some(formats) = formats {
            files.push((
                crate::os::formats_file(VERSION),
                formats.as_bytes().to_vec(),
            ));
        }
        let sums: String = files
            .iter()
            .map(|(name, bytes)| {
                format!("{}  {name}\n", crate::upgrade::signing::sha256_hex(bytes))
            })
            .collect();
        let signature = base64::engine::general_purpose::STANDARD
            .decode(crate::upgrade::signing::sign(pkcs8, sums.as_bytes()).unwrap())
            .unwrap();
        let sums_name = format!("reliaburger-os_{VERSION}.SHA256SUMS");
        files.push((format!("{sums_name}.sig"), signature));
        files.push((sums_name, sums.into_bytes()));
        files
    }

    /// Serve the given files at `/releases/download/{tag}/{file}`, one
    /// tag's files each; returns the channel URL.
    async fn serve_files(files: Vec<(String, String, Vec<u8>)>) -> String {
        let served: Arc<std::collections::HashMap<(String, String), Vec<u8>>> = Arc::new(
            files
                .into_iter()
                .map(|(tag, name, bytes)| ((tag, name), bytes))
                .collect(),
        );
        let app = axum::Router::new().route(
            "/releases/download/{tag}/{file}",
            axum::routing::get(
                move |axum::extract::Path((tag, file)): axum::extract::Path<(String, String)>| {
                    let served = Arc::clone(&served);
                    async move {
                        served
                            .get(&(tag, file))
                            .cloned()
                            .ok_or(axum::http::StatusCode::NOT_FOUND)
                    }
                },
            ),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await });
        format!("http://{address}/releases/download/os-channel/os-channel.json")
    }

    /// Serve OS release `VERSION` for each `(arch, formats)`, every build's
    /// sums signed with one fresh key.
    async fn serve_releases(builds: &[(&str, Option<String>)]) -> (String, ChannelTrust) {
        let (pkcs8, public) = crate::upgrade::signing::generate_keypair().unwrap();
        let mut files = Vec::new();
        for (arch, formats) in builds {
            let tag = format!("os-{VERSION}-{arch}");
            for (name, bytes) in release_files(&pkcs8, formats.as_deref()) {
                files.push((tag.clone(), name, bytes));
            }
        }
        (
            serve_files(files).await,
            ChannelTrust::from_keys(vec![public]),
        )
    }

    fn formats_json(formats: Compatibility) -> String {
        format!(
            "{{\"protocol\":{},\"state\":{},\"version\":\"0.3.5\"}}",
            formats.protocol, formats.state
        )
    }

    const CLUSTER: Compatibility = Compatibility {
        protocol: 61,
        state: 76,
    };

    /// #2566: a 0.3.3 cluster (61/76) told to take an image whose bun is
    /// 0.3.4 (62/77). The first node back would refuse its own state and
    /// its peers, so relish refuses before the leader hears of it.
    #[tokio::test]
    async fn an_os_upgrade_across_a_format_change_is_refused_before_any_node_stages_it() {
        let (client, started) = fake_node(CLUSTER).await;
        let image = Compatibility {
            protocol: 62,
            state: 77,
        };
        let (channel_url, trust) = serve_release(Some(&formats_json(image))).await;

        let error = upgrade_with(&client, Some(VERSION.into()), &channel_url, &trust, false)
            .await
            .unwrap_err()
            .to_string();

        assert!(error.contains("protocol 61 -> 62"), "{error}");
        assert!(error.contains("state 76 -> 77"), "{error}");
        assert!(error.contains("relish netboot"), "{error}");
        assert!(error.contains("relish machines claim"), "{error}");
        assert_eq!(started.load(Ordering::SeqCst), 0, "no rollout was started");
    }

    #[tokio::test]
    async fn an_os_upgrade_whose_bun_speaks_the_clusters_formats_starts_the_rollout() {
        let (client, started) = fake_node(CLUSTER).await;
        let (channel_url, trust) = serve_release(Some(&formats_json(CLUSTER))).await;

        let rollout = upgrade_with(&client, Some(VERSION.into()), &channel_url, &trust, false)
            .await
            .unwrap();

        assert_eq!(rollout.target, VERSION);
        assert_eq!(started.load(Ordering::SeqCst), 1);
    }

    /// Every release built before 0.3.5 lists no formats file. Before 1.0
    /// unknown isn't "the same", and no flag overrides it: the nodes would
    /// refuse to stage it anyway.
    #[tokio::test]
    async fn an_os_upgrade_to_a_release_that_doesnt_say_its_formats_is_refused() {
        let (client, started) = fake_node(CLUSTER).await;
        let (channel_url, trust) = serve_release(None).await;

        let error = upgrade_with(&client, Some(VERSION.into()), &channel_url, &trust, false)
            .await
            .unwrap_err()
            .to_string();

        assert!(error.contains("compatibility.json"), "{error}");
        assert!(error.contains("relish netboot"), "{error}");
        assert_eq!(started.load(Ordering::SeqCst), 0, "no rollout was started");
    }

    /// The formats file is trusted only through the signed sums: a release
    /// whose sums another key signed is refused, as the nodes would.
    #[tokio::test]
    async fn an_os_upgrade_checks_the_releases_signature_before_its_formats() {
        let (client, started) = fake_node(CLUSTER).await;
        let (channel_url, _) = serve_release(Some(&formats_json(CLUSTER))).await;
        let (_, other) = crate::upgrade::signing::generate_keypair().unwrap();

        let error = upgrade_with(
            &client,
            Some(VERSION.into()),
            &channel_url,
            &ChannelTrust::from_keys(vec![other]),
            false,
        )
        .await
        .unwrap_err()
        .to_string();

        assert!(error.contains("signature"), "{error}");
        assert_eq!(started.load(Ordering::SeqCst), 0, "no rollout was started");
    }

    fn member(node_id: &str) -> crate::bun::agent::NodeStatus {
        crate::bun::agent::NodeStatus {
            unreachable_since_unix_ms: None,
            labels_unheard: false,
            node_id: node_id.to_string(),
            address: "127.0.0.1:1".to_string(),
            api_address: None,
            state: "alive".to_string(),
            incarnation: 1,
            is_council: true,
            is_leader: node_id == "n1",
            labels: Default::default(),
        }
    }

    /// An entry node of a cluster whose formats are `formats`, with nodes
    /// `n1` on x86_64 and `n2` on aarch64 answering through its relay. Its
    /// `/v1/upgrade/cluster` answers a plain 503 (an election, say) the
    /// first `busy` times. Returns the client and the rollouts started.
    async fn fake_cluster(formats: Compatibility, busy: usize) -> (BunClient, Arc<AtomicUsize>) {
        let started = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&started);
        let asked = Arc::new(AtomicUsize::new(0));
        let rollout = crate::os::rollout::plan(
            "os-1",
            VERSION,
            "http://example/os-channel/os-channel.json",
            "n1",
            vec![("n1".into(), "127.0.0.1:1".into(), true, "2026.47.0".into())],
            0,
        );
        let version = move |platform: &'static str| {
            axum::Json(serde_json::json!({
                "version": "v0.3.5",
                "platform": platform,
                "compatibility": formats,
            }))
        };
        let app = axum::Router::new()
            .route(
                "/v1/version",
                axum::routing::get(move || async move { version("linux-x86_64") }),
            )
            .route(
                "/v1/nodes/{node}/relay/v1/version",
                axum::routing::get(
                    move |axum::extract::Path(node): axum::extract::Path<String>| async move {
                        version(if node == "n2" {
                            "linux-aarch64"
                        } else {
                            "linux-x86_64"
                        })
                    },
                ),
            )
            .route(
                "/v1/cluster/nodes",
                axum::routing::get(|| async { axum::Json(vec![member("n1"), member("n2")]) }),
            )
            .route(
                "/v1/upgrade/cluster",
                axum::routing::get(move || {
                    let first = asked.fetch_add(1, Ordering::SeqCst) < busy;
                    async move {
                        if first {
                            (
                                axum::http::StatusCode::SERVICE_UNAVAILABLE,
                                axum::Json(serde_json::json!({ "error": "electing a leader" })),
                            )
                        } else {
                            (
                                axum::http::StatusCode::OK,
                                axum::Json(serde_json::json!({})),
                            )
                        }
                    }
                }),
            )
            .route(
                "/v1/os/rollout/start",
                axum::routing::post(move || {
                    counter.fetch_add(1, Ordering::SeqCst);
                    let rollout = rollout.clone();
                    async move { (axum::http::StatusCode::ACCEPTED, axum::Json(rollout)) }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });
        (BunClient::new_with_token(&origin, None), started)
    }

    /// On a cluster, relish asks each node through the entry node's relay
    /// which architecture it runs, and checks that architecture's build:
    /// here the aarch64 one carries a format change the x86_64 one
    /// doesn't, so the upgrade is refused for it.
    #[tokio::test]
    async fn on_a_cluster_each_nodes_architecture_has_its_build_checked() {
        let (client, started) = fake_cluster(CLUSTER, 0).await;
        let changed = Compatibility {
            protocol: 62,
            state: 77,
        };
        let (channel_url, trust) = serve_releases(&[
            ("x86_64", Some(formats_json(CLUSTER))),
            ("aarch64", Some(formats_json(changed))),
        ])
        .await;
        let error = upgrade_with(&client, Some(VERSION.into()), &channel_url, &trust, false)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("protocol 61 -> 62"), "{error}");
        assert_eq!(started.load(Ordering::SeqCst), 0, "no rollout was started");

        let (channel_url, trust) = serve_releases(&[
            ("x86_64", Some(formats_json(CLUSTER))),
            ("aarch64", Some(formats_json(CLUSTER))),
        ])
        .await;
        upgrade_with(&client, Some(VERSION.into()), &channel_url, &trust, false)
            .await
            .unwrap();
        assert_eq!(started.load(Ordering::SeqCst), 1);
    }

    /// A 503 that isn't "no council", such as a leader election, passes:
    /// relish asks again before it gives up.
    #[tokio::test]
    async fn a_transient_503_from_the_cluster_is_asked_again() {
        let (client, started) = fake_cluster(CLUSTER, 1).await;
        let (channel_url, trust) = serve_releases(&[
            ("x86_64", Some(formats_json(CLUSTER))),
            ("aarch64", Some(formats_json(CLUSTER))),
        ])
        .await;
        upgrade_with(&client, Some(VERSION.into()), &channel_url, &trust, false)
            .await
            .unwrap();
        assert_eq!(started.load(Ordering::SeqCst), 1);

        // One that lasts is still an error.
        let (client, started) = fake_cluster(CLUSTER, usize::MAX).await;
        let error = upgrade_with(&client, Some(VERSION.into()), &channel_url, &trust, false)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("electing a leader"), "{error}");
        assert_eq!(started.load(Ordering::SeqCst), 0);
    }

    /// A release host that sends its headers and then nothing would hold
    /// the command for good: each read waits its idle timeout, and nothing
    /// bounded the whole check. Now the check has a deadline.
    #[tokio::test]
    async fn a_release_host_that_never_finishes_fails_the_check_in_time() {
        let (client, _) = fake_node(CLUSTER).await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
            let mut held = Vec::new();
            while let Ok((mut socket, _)) = listener.accept().await {
                // Answer only once the request is in, as `stalling_server`
                // in image.rs does: hyper drops a connection that talks
                // before it has asked anything, so a client slower than
                // this host failed at once with "error sending request"
                // instead of waiting on the body.
                let mut request = Vec::new();
                let mut buffer = [0u8; 1024];
                while !request.ends_with(b"\r\n\r\n") {
                    match socket.read(&mut buffer).await {
                        Ok(0) | Err(_) => break,
                        Ok(read) => request.extend_from_slice(&buffer[..read]),
                    }
                }
                let _ = socket
                    .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 1000\r\n\r\nx")
                    .await;
                held.push(socket);
            }
        });
        let channel_url = format!("http://{address}/releases/download/os-channel/os-channel.json");
        // Every release file comes from the host above, so the check never
        // reaches a signature to verify: any trust will do.
        let (_, public) = crate::upgrade::signing::generate_keypair().unwrap();
        let trust = ChannelTrust::from_keys(vec![public]);
        let started = tokio::time::Instant::now();
        let error = check_formats_within(
            &client,
            &channel_url,
            VERSION,
            &trust,
            std::time::Duration::from_millis(300),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(error.contains("no answer"), "{error}");
        assert!(started.elapsed() < std::time::Duration::from_secs(10));
    }

    /// The files the check reads are a few hundred bytes. A host that sends
    /// far more is refused rather than read into memory.
    #[tokio::test]
    async fn a_release_file_past_the_size_cap_is_refused() {
        let (client, started) = fake_node(CLUSTER).await;
        let (pkcs8, public) = crate::upgrade::signing::generate_keypair().unwrap();
        let tag = format!("os-{VERSION}-x86_64");
        let mut files: Vec<(String, String, Vec<u8>)> =
            release_files(&pkcs8, Some(&formats_json(CLUSTER)))
                .into_iter()
                .map(|(name, bytes)| (tag.clone(), name, bytes))
                .collect();
        let sums_name = format!("reliaburger-os_{VERSION}.SHA256SUMS");
        for (_, name, bytes) in &mut files {
            if *name == sums_name {
                *bytes = vec![b' '; RELEASE_FILE_LIMIT + 1];
            }
        }
        let channel_url = serve_files(files).await;
        let error = upgrade_with(
            &client,
            Some(VERSION.into()),
            &channel_url,
            &ChannelTrust::from_keys(vec![public]),
            false,
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(error.contains("larger than"), "{error}");
        assert_eq!(started.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn the_list_shows_who_is_behind_and_who_is_busy() {
        let nodes = [
            NodeOs {
                node_id: "home-1".into(),
                version: Some("2026.42.0".into()),
                update: OsUpdateState::Idle,
            },
            NodeOs {
                node_id: "home-2".into(),
                version: Some("2026.41.0".into()),
                update: OsUpdateState::Idle,
            },
            NodeOs {
                node_id: "home-3".into(),
                version: Some("2026.41.0".into()),
                update: OsUpdateState::Staging {
                    target: "2026.42.0".into(),
                },
            },
            NodeOs {
                node_id: "laptop".into(),
                version: None,
                update: OsUpdateState::Idle,
            },
        ];
        assert_eq!(
            render_list(Some("2026.42.0"), &nodes),
            "Newest OS release: 2026.42.0\n\n\
             NODE                 OS           NOTE\n\
             home-1               2026.42.0\n\
             home-2               2026.41.0    update available\n\
             home-3               2026.41.0    staging 2026.42.0\n\
             laptop               -            not an appliance, or not answering\n"
        );
    }

    /// A node that can't read its saved state, and one whose state this
    /// relish can't decode, each say so: neither row is blank, and
    /// neither says "update available" as an idle node's would.
    #[test]
    fn the_list_says_when_a_nodes_update_state_cannot_be_read() {
        let nodes = [
            NodeOs {
                node_id: "home-1".into(),
                version: Some("2026.41.0".into()),
                update: OsUpdateState::Unreadable {
                    file: "/var/lib/reliaburger/os-update.json".into(),
                    reason: "no schema number (this Bun reads schema 1)".into(),
                },
            },
            NodeOs {
                node_id: "home-2".into(),
                version: Some("2026.41.0".into()),
                update: crate::os::rollout::update_from_answer(
                    &serde_json::json!({"state": "verifying"}),
                ),
            },
        ];
        assert_eq!(
            render_list(Some("2026.42.0"), &nodes),
            "Newest OS release: 2026.42.0\n\n\
             NODE                 OS           NOTE\n\
             home-1               2026.41.0    can't read its saved update state: \
             /var/lib/reliaburger/os-update.json: no schema number (this Bun reads schema 1)\n\
             home-2               2026.41.0    reports an update state this relish doesn't know\n"
        );
    }

    #[test]
    fn the_list_as_data_keeps_each_nodes_update() {
        let list = OsList {
            newest: None,
            nodes: vec![NodeOs {
                node_id: "home-3".into(),
                version: Some("2026.41.0".into()),
                update: OsUpdateState::Staging {
                    target: "2026.42.0".into(),
                },
            }],
        };
        let json = serde_json::to_value(&list).unwrap();
        assert_eq!(json["newest"], serde_json::Value::Null);
        assert_eq!(json["nodes"][0]["node_id"], "home-3");
        assert_eq!(json["nodes"][0]["version"], "2026.41.0");
        assert_eq!(
            json["nodes"][0]["update"],
            serde_json::to_value(&list.nodes[0].update).unwrap()
        );
    }

    #[test]
    fn a_status_with_no_rollout_is_two_nulls_as_data_and_a_sentence_for_people() {
        let status = OsStatus {
            active: None,
            last: None,
        };
        assert_eq!(
            serde_json::to_value(&status).unwrap(),
            serde_json::json!({"active": null, "last": null})
        );
        assert_eq!(
            status.to_string(),
            "No OS rollout in progress, and none has run.\n"
        );
    }

    #[test]
    fn a_rollout_report_is_the_rollouts_own_record() {
        let rollout = crate::os::rollout::plan(
            "os-1",
            "2026.42.0",
            "https://example/os-channel.json",
            "home-1",
            vec![("home-1".into(), "a".into(), true, "2026.41.0".into())],
            0,
        );
        assert_eq!(
            serde_json::to_value(RolloutReport(rollout.clone())).unwrap(),
            serde_json::to_value(&rollout).unwrap()
        );
        assert_eq!(
            serde_json::to_value(Aborted {
                aborted: "os-1".into()
            })
            .unwrap(),
            serde_json::json!({"aborted": "os-1"})
        );
    }

    fn target(value: &str) -> NetlogTarget {
        value.parse().unwrap()
    }

    fn api_error(status: u16, body: &str) -> RelishError {
        RelishError::ApiError {
            status,
            body: body.to_string(),
        }
    }

    #[test]
    fn neither_flag_shows_the_setting() {
        assert_eq!(
            BootLogsRequest::from_flags(None, false),
            BootLogsRequest::Show
        );
        assert_eq!(
            BootLogsRequest::from_flags(None, true),
            BootLogsRequest::Off
        );
        assert_eq!(
            BootLogsRequest::from_flags(Some(target("10.0.0.1")), false),
            BootLogsRequest::To {
                target: target("10.0.0.1:6666")
            }
        );
    }

    #[test]
    fn a_nodes_answer_becomes_its_boot_log_state() {
        assert_eq!(
            BootLogState::from_answer(Ok(serde_json::json!({"target": "10.42.0.1:6666"}))),
            BootLogState::On {
                target: target("10.42.0.1"),
                warning: None
            }
        );
        assert_eq!(
            BootLogState::from_answer(Ok(
                serde_json::json!({"target": null, "warning": "boot logs stop at the next boot"})
            )),
            BootLogState::Off {
                warning: Some("boot logs stop at the next boot".into())
            }
        );
        assert_eq!(
            BootLogState::from_answer(Err(api_error(
                409,
                r#"{"error":"this node isn't an appliance, so it has no boot logs to send"}"#
            ))),
            BootLogState::NotAnAppliance
        );
        assert_eq!(
            BootLogState::from_answer(Err(api_error(404, ""))),
            BootLogState::Failed {
                reason: "this node's bun predates relish os boot-logs (0.3.3); upgrade it first"
                    .into()
            },
            "a 0.3.2 bun has no boot-logs route"
        );
        assert!(matches!(
            BootLogState::from_answer(Err(api_error(403, "forbidden"))),
            BootLogState::Failed { .. }
        ));
        assert!(matches!(
            BootLogState::from_answer(Ok(serde_json::json!({"target": "laptop"}))),
            BootLogState::Failed { .. }
        ));
    }

    fn report(request: BootLogsRequest, states: Vec<(&str, BootLogState)>) -> BootLogsReport {
        BootLogsReport {
            request,
            nodes: states
                .into_iter()
                .map(|(node_id, state)| NodeBootLogs {
                    node_id: node_id.into(),
                    state,
                })
                .collect(),
        }
    }

    #[test]
    fn the_boot_log_table_shows_each_node_and_why_a_change_waits() {
        let shown = report(
            BootLogsRequest::To {
                target: target("10.42.0.1"),
            },
            vec![
                (
                    "home-1",
                    BootLogState::On {
                        target: target("10.42.0.1"),
                        warning: None,
                    },
                ),
                (
                    "home-2",
                    BootLogState::On {
                        target: target("10.42.0.1"),
                        warning: Some("systemctl failed; boot logs start at the next boot".into()),
                    },
                ),
                ("laptop", BootLogState::NotAnAppliance),
            ],
        );
        assert_eq!(
            shown.to_string(),
            "Boot logs go to 10.42.0.1:6666 over UDP, in cleartext, from now on. \
             `relish machines logs` on that machine shows them.\n\n\
             NODE                 BOOT LOGS\n\
             home-1               to 10.42.0.1:6666\n\
             home-2               to 10.42.0.1:6666 (systemctl failed; boot logs start at the next boot)\n\
             laptop               not an appliance\n"
        );
        assert_eq!(shown.failure(), None);
        let off = report(
            BootLogsRequest::Show,
            vec![("home-1", BootLogState::Off { warning: None })],
        );
        assert_eq!(
            off.to_string(),
            "NODE                 BOOT LOGS\nhome-1               off\n"
        );
    }

    #[test]
    fn boot_logs_as_data_name_the_request_and_each_nodes_state() {
        let shown = report(
            BootLogsRequest::To {
                target: target("10.42.0.1"),
            },
            vec![
                (
                    "home-1",
                    BootLogState::On {
                        target: target("10.42.0.1"),
                        warning: None,
                    },
                ),
                ("home-2", BootLogState::Off { warning: None }),
                ("laptop", BootLogState::NotAnAppliance),
                (
                    "gone",
                    BootLogState::Failed {
                        reason: "timed out".into(),
                    },
                ),
            ],
        );
        assert_eq!(
            serde_json::to_value(&shown).unwrap(),
            serde_json::json!({
                "request": {"action": "to", "target": "10.42.0.1:6666"},
                "nodes": [
                    {"node_id": "home-1", "state": "on", "target": "10.42.0.1:6666"},
                    {"node_id": "home-2", "state": "off"},
                    {"node_id": "laptop", "state": "not_an_appliance"},
                    {"node_id": "gone", "state": "failed", "reason": "timed out"},
                ]
            })
        );
    }

    #[test]
    fn a_change_fails_when_a_node_missed_it_or_none_could_make_it() {
        let failed = BootLogState::Failed {
            reason: "timed out".into(),
        };
        assert_eq!(
            report(BootLogsRequest::Off, vec![("gone", failed.clone())]).failure(),
            Some(
                "boot logs may not have changed on gone; run `relish os boot-logs` to check".into()
            )
        );
        assert_eq!(
            report(
                BootLogsRequest::Off,
                vec![("laptop", BootLogState::NotAnAppliance)]
            )
            .failure(),
            Some("no node here is an appliance".into())
        );
        // Only showing never fails: an unreachable node is in the table.
        assert_eq!(
            report(BootLogsRequest::Show, vec![("gone", failed)]).failure(),
            None
        );
    }

    #[test]
    fn a_paused_rollout_says_why_and_what_to_do() {
        let mut rollout = crate::os::rollout::plan(
            "os-1",
            "2026.42.0",
            "https://example/os-channel.json",
            "home-1",
            vec![
                ("home-1".into(), "a".into(), true, "2026.41.0".into()),
                ("home-4".into(), "b".into(), false, "2026.41.0".into()),
            ],
            0,
        );
        rollout.nodes[0].phase = OsNodePhase::Failed {
            reason: "booted 2026.41.0 instead".into(),
        };
        rollout.phase = OsRolloutPhase::Paused {
            reason: "home-4: booted 2026.41.0 instead".into(),
        };
        assert_eq!(
            render_rollout(&rollout),
            "OS rollout os-1 to 2026.42.0: paused: home-4: booted 2026.41.0 instead\n  \
             `relish os resume` retries that node, or gives a stalled drain more time; \
             `relish os abort` stops\n\n\
             NODE                 ROLE     FROM         PHASE\n\
             home-4               worker   2026.41.0    failed: booted 2026.41.0 instead\n\
             home-1               council  2026.41.0    waiting\n"
        );
    }

    /// #661: a node whose drain stalled says so, that it's still cordoned,
    /// and where to see what's left.
    #[test]
    fn a_stalled_drain_names_the_node_and_its_drain_status() {
        let mut rollout = crate::os::rollout::plan(
            "os-1",
            "2026.42.0",
            "https://example/os-channel.json",
            "home-1",
            vec![
                ("home-1".into(), "a".into(), true, "2026.41.0".into()),
                ("home-4".into(), "b".into(), false, "2026.41.0".into()),
            ],
            0,
        );
        rollout.nodes[0].phase = OsNodePhase::DrainStalled {
            reason: "home-4: its drain didn't finish".into(),
        };
        rollout.nodes[1].phase = OsNodePhase::Draining;
        let rendered = render_rollout(&rollout);
        assert!(
            rendered.contains(
                "home-4               worker   2026.41.0    drain stalled, still cordoned \
                 (relish drain status home-4)"
            ),
            "{rendered}"
        );
        assert!(
            rendered.contains("draining (relish drain status home-1)"),
            "{rendered}"
        );
    }
}
