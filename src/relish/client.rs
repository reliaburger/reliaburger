/// HTTP client for talking to the Bun agent.
///
/// Sends requests to the Bun local API at `http://127.0.0.1:9117`.
/// Used by Relish CLI commands when a live agent is available.
///
/// The `apply` endpoint returns Server-Sent Events, which the client
/// reads incrementally — printing progress to stderr and collecting
/// the final result.
use rustls::pki_types::{CertificateDer, pem::PemObject};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

use crate::bun::agent::{ApplyEvent, ApplyResult, CouncilStatus, InstanceStatus, NodeStatus};
use crate::config::Config;

use super::RelishError;

/// One API token as `GET /v1/token/list` describes it; never the secret.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TokenSummary {
    /// Token name, as given to `relish token create`.
    pub name: String,
    /// Role the token grants.
    pub role: String,
    /// A person's token or an agent's.
    #[serde(default)]
    pub kind: crate::sesame::types::TokenKind,
    /// The apps and namespaces the token is confined to.
    #[serde(default)]
    pub scope: TokenScopeSummary,
    /// Creation time, Unix seconds.
    pub created_at: u64,
    /// Expiry, Unix seconds; `None` for a token that never expires.
    pub expires_at: Option<u64>,
    /// The latest request any node authenticated with it, Unix seconds;
    /// `None` when no node has seen it used since that node started.
    #[serde(default)]
    pub last_used: Option<u64>,
    /// An agent token's grant to inject and clear workload faults (#2845),
    /// naming the person who made it; `None` for every other token.
    #[serde(default)]
    pub fault_grant: Option<crate::sesame::types::FaultGrant>,
}

/// A token's confinement; `None` for either list means no restriction.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TokenScopeSummary {
    /// The apps it may act on.
    #[serde(default)]
    pub apps: Option<Vec<String>>,
    /// The namespaces it may act in.
    #[serde(default)]
    pub namespaces: Option<Vec<String>>,
}

/// `GET /v1/token/list`: the tokens, and the members whose last-use times
/// are missing.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TokenListing {
    /// Every token in the cluster.
    pub tokens: Vec<TokenSummary>,
    /// One line per member that didn't answer.
    #[serde(default)]
    pub warnings: Vec<String>,
}

/// How long a token being created should live.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenLifetime {
    /// The answering node's `[security.tokens] default_ttl` (90 days unless
    /// configured); Admin tokens are exempt.
    Default,
    /// This many days (`--ttl-days`).
    Days(u64),
    /// No expiry (`--no-expiry`).
    Never,
    /// This many seconds (`--ttl`), for an agent token.
    Seconds(u64),
}

/// A token for `relish token create` to ask for.
#[derive(Debug, Clone)]
pub struct TokenRequest {
    /// Token name.
    pub name: String,
    /// `admin`, `deployer` or `read-only`.
    pub role: String,
    /// The apps it is confined to, if any.
    pub apps: Option<Vec<String>>,
    /// The namespaces it is confined to, if any.
    pub namespaces: Option<Vec<String>>,
    /// How long it lives.
    pub lifetime: TokenLifetime,
    /// Take over the `[permission]` spec already keyed by this name.
    pub inherit_permissions: bool,
    /// An agent token (#1682): read-only unless `deployer`, never `admin`.
    pub agent: bool,
    /// An agent token's fault grant (#2845): it may inject and clear
    /// workload faults in its namespaces.
    pub faults: bool,
}

/// A secret the cluster just issued, shown once.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
pub struct IssuedToken {
    /// The plaintext secret.
    pub token: String,
    /// When it expires, Unix seconds; `None` for never.
    #[serde(default)]
    pub expires_at: Option<u64>,
    /// After a rotation, until when the old secret keeps working, Unix
    /// seconds; `None` when it stopped at once (or for a new token).
    #[serde(default)]
    pub previous_valid_until: Option<u64>,
}

/// The build a Bun agent reports on `/v1/version`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
pub struct AgentVersion {
    /// Cargo version, as `BinaryVersion` displays it (`v0.1.1`).
    pub version: String,
    /// Commit the binary was built from, when the build knew it.
    #[serde(default)]
    pub commit: Option<String>,
    /// SHA-256 of the running binary. Absent when the agent runs without
    /// its self-upgrade manager, which is what hashes it.
    #[serde(default)]
    pub binary_sha256: Option<String>,
    /// The appliance OS version; absent off an appliance.
    #[serde(default)]
    pub os_version: Option<String>,
    /// The node's OS update in progress, or how the last one ended.
    #[serde(default)]
    pub os_update: crate::os::rollout::OsUpdateState,
    /// The first line of the node's `runc --version` (`runc version 1.3.4`);
    /// absent on a node without runc (#2897).
    #[serde(default)]
    pub runc_version: Option<String>,
    /// `{os}-{arch}` the agent runs on: which release artefact fits it.
    #[serde(default)]
    pub platform: Option<String>,
    /// The cluster formats the agent speaks.
    #[serde(default)]
    pub compatibility: Option<crate::compatibility::Compatibility>,
    /// The node's name in the cluster (`local` for a standalone node), so a
    /// caller knows which node it's connected to (#2682).
    #[serde(default)]
    pub node: Option<String>,
}

/// Client for the Bun agent HTTP API.
#[derive(Clone)]
pub struct BunClient {
    base_url: String,
    client: Result<reqwest::Client, Unusable>,
    /// The client for streaming responses. It sets no deadline of its own:
    /// [`StreamBody`] applies [`ClientTimeouts`] as it reads.
    stream_client: Result<reqwest::Client, Unusable>,
    /// The deadlines requests through this client get.
    timeouts: ClientTimeouts,
    websocket_tls: Option<std::sync::Arc<rustls::ClientConfig>>,
    token: Option<String>,
    ca_pem: Option<Vec<u8>>,
    service_endpoints: Option<crate::bun::capabilities::ServiceEndpoints>,
    /// Ask writes to break any agent lease in their way (`--break-lease`,
    /// #1686).
    break_lease: bool,
}

/// Why a [`BunClient`] can't send anything, reported when a command first
/// talks to the cluster.
#[derive(Debug, Clone)]
enum Unusable {
    /// Its configuration is broken: an unreadable CA certificate, say.
    Config(String),
    /// None of the context's endpoints answered (#2241).
    NoEndpointAnswered(Vec<super::EndpointAttempt>),
}

impl Unusable {
    fn error(&self) -> RelishError {
        match self {
            Unusable::Config(reason) => RelishError::ClientConfig(reason.clone()),
            Unusable::NoEndpointAnswered(attempts) => RelishError::NoEndpointAnswered {
                attempts: attempts.clone(),
            },
        }
    }
}

/// Options for fetching or streaming logs.
///
/// `grep` and `start` are also sent server-side where the endpoint
/// supports them; `json_field` is client-side only (there is no
/// server-side equivalent).
/// Outcome of an agent-side log export (`POST /v1/logs/export`).
#[derive(Debug, Clone, serde::Deserialize)]
pub struct LogsExportOutcome {
    /// Files newly shipped to the destination.
    pub files_exported: u64,
    /// Total bytes written.
    pub bytes_written: u64,
    /// The node name the agent filed the export under.
    pub node_id: String,
    /// False when the files landed but the export checkpoint could not be
    /// persisted — a later export may re-ship the same files.
    pub checkpoint_saved: bool,
}

/// Print one event of a followed log stream: lines to stdout (after the
/// client-side filters), warnings to stderr.
fn print_followed_event(event: &crate::ketchup::sse::SseEvent, filter: &LineFilter) {
    if event.event.as_deref() == Some(crate::ketchup::sse::WARNING_EVENT) {
        eprintln!("warning: {}", event.data);
    } else if filter.matches(&event.data) {
        println!("{}", event.data);
    }
}

#[derive(Debug, Clone, Default)]
pub struct LogOptions {
    pub tail: Option<usize>,
    pub follow: bool,
    /// Keep only lines matching this regular expression.
    pub grep: Option<String>,
    /// Keep only entries at or after this unix timestamp (seconds).
    pub start: Option<u64>,
    /// Keep only entries at or before this unix timestamp (seconds).
    pub end: Option<u64>,
    /// Keep only this instance's lines (`default__web-0`).
    pub instance: Option<String>,
    /// Keep only lines written to this stream.
    pub stream: Option<crate::ketchup::types::LogStream>,
    /// Keep only lines that parse as JSON where `field == value`.
    pub json_field: Option<(String, String)>,
}

/// The filters a client applies to each line itself, compiled once per
/// command: a followed stream can carry thousands of lines.
#[derive(Debug, Clone)]
pub(crate) struct LineFilter {
    grep: Option<regex::Regex>,
    json_field: Option<(String, String)>,
}

impl LineFilter {
    /// Regular-expression grep plus the JSON field match.
    fn matches(&self, line: &str) -> bool {
        if let Some(grep) = &self.grep
            && !grep.is_match(line)
        {
            return false;
        }
        if let Some((ref key, ref want)) = self.json_field {
            let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
                return false;
            };
            let Some(field) = value.get(key) else {
                return false;
            };
            // Compare string fields directly; render other JSON types
            // (numbers, bools) to text so `level=3` matches `"level": 3`.
            let found = match field.as_str() {
                Some(s) => s == want,
                None => &field.to_string() == want,
            };
            if !found {
                return false;
            }
        }
        true
    }
}

impl LogOptions {
    /// Query parameters understood by the server-side log endpoints.
    fn query_params(&self) -> Vec<(String, String)> {
        let mut params = Vec::new();
        if let Some(n) = self.tail {
            params.push(("tail".to_string(), n.to_string()));
        }
        if let Some(ref g) = self.grep {
            params.push(("grep".to_string(), g.clone()));
        }
        if let Some(s) = self.start {
            params.push(("start".to_string(), s.to_string()));
        }
        if let Some(e) = self.end {
            params.push(("end".to_string(), e.to_string()));
        }
        if let Some(ref i) = self.instance {
            params.push(("instance".to_string(), i.clone()));
        }
        if let Some(s) = self.stream {
            params.push(("stream".to_string(), s.as_str().to_string()));
        }
        params
    }

    /// The per-line filter. `relish logs` has already refused a pattern that
    /// doesn't compile; a caller that hands one in directly gets it matched
    /// literally rather than an error.
    pub(crate) fn line_filter(&self) -> LineFilter {
        let grep = self.grep.as_deref().map(|pattern| {
            regex::Regex::new(pattern).unwrap_or_else(|_| {
                // An escaped pattern is a plain literal. It compiles unless it
                // is past regex's size limit, megabytes longer than any
                // command line.
                regex::Regex::new(&regex::escape(pattern)).expect("an escaped pattern compiles")
            })
        });
        LineFilter {
            grep,
            json_field: self.json_field.clone(),
        }
    }
}

/// The lines a log query found, before rendering.
#[derive(Debug, Clone)]
pub enum LogLines {
    /// Entries from the log store, which say when, where and on which stream
    /// each line was written. Already filtered.
    Stored(Vec<crate::ketchup::types::LogEntry>),
    /// Lines from the agent's own capture, which says none of that. Already
    /// filtered.
    Captured(Vec<String>),
}

impl LogLines {
    /// The lines as `relish logs` prints them for people.
    pub fn render(&self) -> String {
        match self {
            LogLines::Stored(entries) => render_log_entries(entries),
            LogLines::Captured(lines) => lines.join("\n"),
        }
    }
}

/// Render queried log entries as lines, oldest first.
///
/// When the lines come from more than one instance, each line starts with
/// `[instance] `. During a rolling deploy or after a restart an old and a new
/// instance both appear in a tail, and unlabelled their output reads as one
/// app skipping values.
fn render_log_entries(shown: &[crate::ketchup::types::LogEntry]) -> String {
    // A run is one instance on one node. An instance that moves keeps its
    // name, and the view interleaves its two runs by two nodes' clocks, so
    // the label names the node wherever the name alone would hide the move.
    let runs: std::collections::BTreeSet<(Option<&str>, Option<&str>)> = shown
        .iter()
        .map(|entry| (entry.instance.as_deref(), entry.node.as_deref()))
        .collect();
    let label = runs.len() > 1;
    let mut output = String::new();
    for entry in shown {
        if label {
            output.push_str(&format!("[{}] ", run_label(entry, &runs)));
        }
        output.push_str(&entry.line);
        output.push('\n');
    }
    output.pop();
    output
}

/// `instance`, or `instance@node` when that instance name ran on more than
/// one node in `runs`.
fn run_label(
    entry: &crate::ketchup::types::LogEntry,
    runs: &std::collections::BTreeSet<(Option<&str>, Option<&str>)>,
) -> String {
    let instance = entry.instance.as_deref();
    let name = instance.unwrap_or("-");
    let moved = runs.iter().filter(|(other, _)| *other == instance).count() > 1;
    match &entry.node {
        Some(node) if moved => format!("{name}@{node}"),
        _ => name.to_string(),
    }
}

/// How long [`BunClient::release_test_lease`] waits for server-confirmed
/// cleanup: the product's own bound for an owner to retire a released lease's
/// resources, with the default runtime configuration.
pub fn lease_release_budget() -> std::time::Duration {
    crate::cluster::orchestrate::lease_retirement_bound(
        crate::config::node::RuntimeSection::default().stop_confirmation_timeout(),
    )
}

/// How long [`BunClient::clear_fault`] keeps asking while the owning node
/// answers 504 because the leader has not yet released a node fault's
/// reservation. The leader releases it once it sees the healed node alive,
/// which takes a gossip round or two; each attempt already waits up to 4 s on
/// the owning node (its agent's answer plus the release wait).
pub const FAULT_CLEAR_RETRY_BUDGET: std::time::Duration = std::time::Duration::from_secs(30);
/// Pause between those attempts.
/// The status relish reports for a stream's `Error` event that names none:
/// one from a server before #2157, or a failure with no status of its own.
const STREAM_ERROR_STATUS: u16 = 500;

/// The error an apply or rollback stream ended with. The stream answered
/// `200` before the failure, so the event carries the status the failure
/// answers on its own (404 for an image nobody built, #2157).
fn stream_error(message: String, status: Option<u16>) -> RelishError {
    RelishError::ApiError {
        status: status.unwrap_or(STREAM_ERROR_STATUS),
        body: message,
    }
}

const FAULT_CLEAR_RETRY_PAUSE: std::time::Duration = std::time::Duration::from_millis(500);

/// Attach an `Idempotency-Key` header when the caller has one.
fn with_idempotency_key(
    request: reqwest::RequestBuilder,
    key: Option<&str>,
) -> reqwest::RequestBuilder {
    match key {
        Some(key) => request.header("Idempotency-Key", key),
        None => request,
    }
}

async fn json_or_api_error<T: serde::de::DeserializeOwned>(
    response: reqwest::Response,
) -> Result<T, RelishError> {
    let status = response.status().as_u16();
    if !response.status().is_success() {
        let body = response.text().await.unwrap_or_default();
        return Err(RelishError::ApiError { status, body });
    }
    response.json().await.map_err(|e| RelishError::ApiError {
        status: 0,
        body: format!("failed to parse response: {e}"),
    })
}

/// Classify a reqwest error: a connection that never carried the request, a
/// request that timed out after it was sent, or a body that didn't parse.
fn classify_error(e: reqwest::Error) -> RelishError {
    // A connection that never opened reached no agent, even when it gave up
    // by timing out, which is how a firewall that drops packets looks. Only
    // a request that got through may still be running.
    if e.is_connect() {
        unreachable(&e)
    } else if e.is_timeout() {
        RelishError::RequestTimeout
    } else if e.is_decode() {
        RelishError::ApiError {
            status: 0,
            body: format!("failed to parse response: {e}"),
        }
    } else {
        unreachable(&e)
    }
}

/// The agent couldn't be reached: the endpoint the request dialled, and why.
fn unreachable(error: &reqwest::Error) -> RelishError {
    let endpoint = error
        .url()
        .map(|url| url.origin().ascii_serialization())
        .unwrap_or_else(|| "the configured endpoint".to_string());
    RelishError::AgentUnreachable {
        endpoint,
        cause: unreachable_cause(error),
    }
}

/// Walk the error's sources for the reason the connection failed. reqwest
/// wraps hyper, which wraps the resolver, the socket and rustls, so the
/// useful part is several layers down.
fn unreachable_cause(error: &reqwest::Error) -> super::UnreachableCause {
    use super::UnreachableCause;
    let mut deepest = error.to_string();
    let mut said_dns = false;
    let mut source: Option<&(dyn std::error::Error + 'static)> = Some(error);
    while let Some(current) = source {
        if let Some(cause) = io_cause(current) {
            return cause;
        }
        let text = current.to_string();
        // hyper-util's resolver error has no type of its own to match on.
        said_dns |= text.contains("dns error") || text.contains("failed to lookup address");
        deepest = text;
        source = current.source();
    }
    if error.is_timeout() {
        UnreachableCause::TimedOut
    } else if said_dns {
        UnreachableCause::NameResolution
    } else {
        UnreachableCause::Other(deepest)
    }
}

/// The cause one link of the chain names, if it's a rustls error or an
/// `io::Error` that says what happened. hyper wraps rustls's error in one
/// `io::Error` inside another, and `io::Error::source` skips the error it
/// wraps, so this looks inside each wrapper itself.
fn io_cause(error: &(dyn std::error::Error + 'static)) -> Option<super::UnreachableCause> {
    use super::UnreachableCause;
    if let Some(tls) = error.downcast_ref::<rustls::Error>() {
        return Some(match tls {
            rustls::Error::InvalidCertificate(_) => {
                UnreachableCause::UntrustedCertificate(tls.to_string())
            }
            _ => UnreachableCause::Tls(tls.to_string()),
        });
    }
    let io = error.downcast_ref::<std::io::Error>()?;
    match io.kind() {
        std::io::ErrorKind::ConnectionRefused => Some(UnreachableCause::Refused),
        std::io::ErrorKind::TimedOut => Some(UnreachableCause::TimedOut),
        _ => {
            let inner: &(dyn std::error::Error + 'static) = io.get_ref()?;
            io_cause(inner)
        }
    }
}

async fn parse_typed_response<T: serde::de::DeserializeOwned>(
    response: reqwest::Response,
) -> Result<T, RelishError> {
    let status = response.status().as_u16();
    if !response.status().is_success() {
        let body = response.text().await.unwrap_or_default();
        return Err(RelishError::ApiError { status, body });
    }
    response
        .json()
        .await
        .map_err(|error| RelishError::ApiError {
            status: 0,
            body: format!("failed to parse response: {error}"),
        })
}

/// The `--token` CLI override, set once from `main` before any client is built.
static CLI_TOKEN: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();

/// The `--ca-cert` CLI override (path to the cluster CA PEM), set once from
/// `main`. When present, the CLI reaches the agent API over HTTPS trusting
/// this CA.
static CLI_CA_CERT: std::sync::OnceLock<Option<std::path::PathBuf>> = std::sync::OnceLock::new();

/// How long a command waits for the agent to accept a connection.
const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// What a name in a request path names, for the error that refuses a bad one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NameKind {
    /// An app's (or job's) name.
    App,
    /// A namespace's name.
    Namespace,
}

impl std::fmt::Display for NameKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            NameKind::App => "app",
            NameKind::Namespace => "namespace",
        })
    }
}

/// `name`, if it's a name the cluster could hold: a lowercase DNS label.
///
/// Such a name needs no escaping in a URL. Anything else is refused before
/// it reaches one, where `..` would climb to another route and `?` would
/// start a query: `relish stop ../delete/web` must not delete `web`.
fn checked_name(kind: NameKind, name: &str) -> Result<&str, RelishError> {
    if crate::config::validate::valid_workload_label(name) {
        Ok(name)
    } else {
        Err(RelishError::InvalidName {
            kind,
            name: name.to_string(),
        })
    }
}

/// A refused WebSocket handshake as the API's own error, with its status
/// and body, so a `403` reads like any other refusal.
fn websocket_refusal(error: tokio_tungstenite::tungstenite::Error) -> RelishError {
    match error {
        tokio_tungstenite::tungstenite::Error::Http(response) => {
            let status = response.status().as_u16();
            let body = response
                .body()
                .as_deref()
                .map(|body| String::from_utf8_lossy(body).into_owned())
                .unwrap_or_default();
            RelishError::ApiError { status, body }
        }
        other => RelishError::WebSocket(other.to_string()),
    }
}

/// A port-forward query, URL-encoded.
fn forward_query_string(query: &crate::bun::port_forward::ForwardQuery) -> String {
    let mut encoded = url::form_urlencoded::Serializer::new(String::new());
    if let Some(port) = query.port {
        encoded.append_pair("port", &port.to_string());
    }
    if let Some(instance) = &query.instance {
        encoded.append_pair("instance", instance);
    }
    if let Some(generation) = query.generation {
        encoded.append_pair("generation", &generation.to_string());
    }
    encoded.finish()
}

/// `{route}/{app}/{namespace}`, with both names checked.
fn app_path(route: &str, app: &str, namespace: &str) -> Result<String, RelishError> {
    Ok(format!(
        "{route}/{}/{}",
        checked_name(NameKind::App, app)?,
        checked_name(NameKind::Namespace, namespace)?
    ))
}

/// `/v1/snapshots/{namespace}/{app}`, with both names checked.
fn snapshots_path(app: &str, namespace: &str) -> Result<String, RelishError> {
    Ok(format!(
        "/v1/snapshots/{}/{}",
        checked_name(NameKind::Namespace, namespace)?,
        checked_name(NameKind::App, app)?
    ))
}

/// Free text (a snapshot's, service's or policy's name) as one path
/// segment: every byte outside
/// RFC 3986's unreserved set is percent-encoded, and the dot segments,
/// which a URL parser resolves even when encoded, are refused.
fn path_segment(text: &str) -> Result<String, RelishError> {
    if text.is_empty() || text == "." || text == ".." {
        return Err(RelishError::InvalidFlag {
            flag: "name".to_string(),
            reason: format!("{text:?} can't be one segment of a request path"),
        });
    }
    Ok(text
        .bytes()
        .map(|byte| {
            if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
                char::from(byte).to_string()
            } else {
                format!("%{byte:02X}")
            }
        })
        .collect())
}

/// How long an ordinary request may take from start to finish.
const REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);

/// How long a streaming response may stay silent before the command gives up.
/// The agent sends an SSE keep-alive every 15 s, so this is four missed ones.
const STREAM_IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// How long `relish apply` or `rollback` follows a deploy's progress before
/// it gives up. Keep-alives hold a stream open, so without this a wedged
/// deploy would hold an unattended script for ever.
const DEPLOY_STREAM_DEADLINE: std::time::Duration = std::time::Duration::from_secs(30 * 60);

/// The deadlines a [`BunClient`] applies.
#[derive(Debug, Clone, Copy)]
struct ClientTimeouts {
    /// Total deadline for a request that answers in one go, and for the
    /// wait until a stream's headers arrive.
    request: std::time::Duration,
    /// Longest silence a streaming response may have.
    stream_idle: std::time::Duration,
    /// Total deadline for following a deploy's progress stream.
    deploy_stream: std::time::Duration,
}

impl Default for ClientTimeouts {
    fn default() -> Self {
        Self {
            request: REQUEST_TIMEOUT,
            stream_idle: STREAM_IDLE_TIMEOUT,
            deploy_stream: DEPLOY_STREAM_DEADLINE,
        }
    }
}

/// A streaming response's body, read chunk by chunk under the client's
/// deadlines: a silence of `idle` ends it, and so does `deadline`.
struct StreamBody {
    response: reqwest::Response,
    idle: std::time::Duration,
    /// When to stop, and the deadline's length for the error.
    deadline: Option<(tokio::time::Instant, std::time::Duration)>,
}

impl StreamBody {
    /// The next chunk, `None` when the body ends.
    async fn next(&mut self) -> Option<Result<Vec<u8>, RelishError>> {
        let mut wait = self.idle;
        let mut deadline_first = None;
        if let Some((at, length)) = self.deadline {
            let left = at.saturating_duration_since(tokio::time::Instant::now());
            if left <= wait {
                wait = left;
                deadline_first = Some(length);
            }
        }
        match tokio::time::timeout(wait, self.response.chunk()).await {
            Ok(Ok(Some(chunk))) => Some(Ok(chunk.to_vec())),
            Ok(Ok(None)) => None,
            Ok(Err(error)) => Some(Err(classify_error(error))),
            Err(_) => Some(Err(match deadline_first {
                Some(length) => RelishError::DeployStreamDeadline {
                    seconds: length.as_secs(),
                },
                None => RelishError::RequestTimeout,
            })),
        }
    }
}

/// The rustls config that trusts the cluster CA, when one is configured.
fn cluster_tls(
    ca_pem: Option<&[u8]>,
) -> Result<Option<std::sync::Arc<rustls::ClientConfig>>, String> {
    let Some(pem) = ca_pem else {
        return Ok(None);
    };
    let certificates = CertificateDer::pem_slice_iter(pem)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| format!("invalid cluster CA PEM: {error}"))?;
    if certificates.is_empty() {
        return Err("cluster CA PEM contains no certificates".to_string());
    }
    let mut roots = rustls::RootCertStore::empty();
    for certificate in certificates {
        roots
            .add(certificate)
            .map_err(|error| format!("invalid cluster CA certificate: {error}"))?;
    }
    Ok(Some(super::tls::cluster_config(roots)?))
}

/// An HTTP client for the agent API, with the token and cluster TLS applied
/// and `deadlines` adding its timeouts.
fn http_client(
    token: Option<&str>,
    tls: Option<std::sync::Arc<rustls::ClientConfig>>,
    deadlines: impl FnOnce(reqwest::ClientBuilder) -> reqwest::ClientBuilder,
) -> Result<reqwest::Client, String> {
    let mut builder = deadlines(crate::http_client::builder())
        // A firewall that drops packets would otherwise hold every
        // command for the operating system's own connect timeout.
        .connect_timeout(CONNECT_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none());
    if let Some(token) = token {
        let mut headers = reqwest::header::HeaderMap::new();
        let mut value = reqwest::header::HeaderValue::from_str(&format!("Bearer {token}"))
            .map_err(|_| "invalid bearer token header".to_string())?;
        value.set_sensitive(true);
        headers.insert(reqwest::header::AUTHORIZATION, value);
        builder = builder.default_headers(headers);
    }
    if let Some(tls) = tls {
        builder = builder.use_preconfigured_tls((*tls).clone());
    }
    builder
        .build()
        .map_err(|error| format!("failed to create HTTP client: {error}"))
}

/// The `--endpoint` CLI override, set once from `main` before dispatch.
static CLI_ENDPOINT: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();

/// Whether the `--endpoint` flag itself was given, rather than
/// `RELIABURGER_ENDPOINT`, which [`CLI_ENDPOINT`] doesn't tell apart.
static CLI_ENDPOINT_FLAG: std::sync::OnceLock<bool> = std::sync::OnceLock::new();

/// What the `RELIABURGER_*` variables this command runs with (less any a
/// flag beats) do to the saved context, worked out once from `main` by
/// [`record_environment`] (#2595). Reading it never touches a file, so
/// async code can ask. A test process never records it, so what a test's
/// shell exports can't change what the code under test says.
struct RecordedEnvironment {
    /// The variables that override the saved context.
    overrides: super::overrides::ContextOverrides,
    /// What to add to a 401.
    auth_hint: Option<String>,
}

static ENVIRONMENT: std::sync::OnceLock<RecordedEnvironment> = std::sync::OnceLock::new();

/// The token `relish mcp` made for itself from an admin context (#1730),
/// read-only or, with `--propose`, a deployer agent one, sent in place of
/// the context's own token. A `std` lock, not a tokio one, because
/// [`resolve_token`] is synchronous and holds it only to clone the string,
/// never across an `.await`.
// One per process, like the CLI_* statics above, so each `relish::mcp`
// test that sets it needs a process of its own. nextest gives every test
// one; under plain `cargo test` those tests re-run themselves in a child
// (`ran_in_its_own_process`, #1876).
static MCP_TOKEN: std::sync::RwLock<Option<String>> = std::sync::RwLock::new(None);

/// Send `token` in place of the managed context's admin token from now on,
/// or stop doing so with `None`. Only `relish mcp` calls this. An explicit
/// `--token` or `RELIABURGER_TOKEN` still wins.
pub fn set_mcp_token(token: Option<String>) {
    // A poisoned lock means a panic mid-write of an `Option<String>`, which
    // can't leave it half-written; take the value either way.
    let mut slot = MCP_TOKEN
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *slot = token;
}

fn mcp_token() -> Option<String> {
    MCP_TOKEN
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

/// An invalid Bun API base URL supplied through Relish's connection options.
#[derive(Debug, thiserror::Error)]
pub enum EndpointError {
    /// The value isn't an absolute URL.
    #[error("invalid endpoint URL: {0}")]
    InvalidUrl(url::ParseError),
    /// The URL has no host component.
    #[error("endpoint URL is missing a host")]
    MissingHost,
    /// The URL embeds user-info.
    #[error("endpoint URL must not contain credentials")]
    Credentials,
    /// The URL includes components that can't be part of an API base URL.
    #[error("endpoint URL must not contain a query or fragment")]
    QueryOrFragment,
    /// A non-loopback endpoint selected plaintext HTTP.
    #[error("remote Bun endpoints must use HTTPS")]
    RemotePlaintext,
    /// The scheme isn't supported by the HTTP client.
    #[error("endpoint URL must use HTTP or HTTPS")]
    UnsupportedScheme,
}

crate::error_chain::cause_from!(EndpointError::InvalidUrl(url::ParseError),);

/// Record the `--token` CLI flag. Call once, in `main`, before dispatch.
pub fn set_cli_token(token: Option<String>) {
    let _ = CLI_TOKEN.set(token);
}

/// Record the `--ca-cert` CLI flag. Call once, in `main`, before dispatch.
pub fn set_cli_ca_cert(path: Option<std::path::PathBuf>) {
    let _ = CLI_CA_CERT.set(path);
}

/// Record the API endpoint before dispatch, falling back to
/// `RELIABURGER_ENDPOINT` when the flag is absent. Remote plaintext and
/// credential-bearing URLs are rejected before a bearer token can be sent.
pub fn set_cli_endpoint(endpoint: Option<String>) -> Result<(), EndpointError> {
    let _ = CLI_ENDPOINT_FLAG.set(endpoint.is_some());
    let endpoint = pick_endpoint(Some(&endpoint), std::env::var("RELIABURGER_ENDPOINT").ok());
    if let Some(ref value) = endpoint {
        validate_endpoint(value)?;
    }
    let _ = CLI_ENDPOINT.set(endpoint);
    Ok(())
}

/// Resolve the CA cert path: `--ca-cert` flag, else `RELIABURGER_CA_CERT`
/// unless it's blank, as for the endpoint and token (#1695).
fn resolve_ca_cert() -> Option<std::path::PathBuf> {
    match CLI_CA_CERT.get() {
        Some(Some(p)) => Some(p.clone()),
        _ => unless_blank(std::env::var("RELIABURGER_CA_CERT").ok()).map(std::path::PathBuf::from),
    }
}

/// Record the `RELIABURGER_*` variables for [`auth_failure_hint`] and
/// [`context_overrides`]. Call once, in `main`, after the `set_cli_*`
/// functions, so a variable its flag beats is left out. It reads the saved
/// context.
pub fn record_environment() {
    use super::overrides::{ContextOverrides, Environment, Variable};
    let mut environment = Environment::from_process();
    if CLI_ENDPOINT_FLAG.get().copied().unwrap_or(false) {
        environment = environment.without(Variable::Endpoint);
    }
    if matches!(CLI_TOKEN.get(), Some(Some(_))) {
        environment = environment.without(Variable::Token);
    }
    if matches!(CLI_CA_CERT.get(), Some(Some(_))) {
        environment = environment.without(Variable::CaCert);
    }
    let context = saved_context();
    // With no context, every variable set is a suspect for a 401.
    let suspects = match &context {
        Some(context) => environment.overriding(context),
        None => environment.set(),
    };
    let auth_hint = super::overrides::auth_hint(&suspects, token_origin() != TokenOrigin::Absent);
    let overrides = ContextOverrides {
        has_context: context.is_some(),
        variables: if context.is_some() {
            suspects
        } else {
            Vec::new()
        },
    };
    let _ = ENVIRONMENT.set(RecordedEnvironment {
        overrides,
        auth_hint,
    });
}

/// The saved context, when there is one relish can read.
fn saved_context() -> Option<super::local_context::LocalContext> {
    super::local_context::default_path()
        .and_then(|path| super::local_context::LocalContext::load(&path))
        .ok()
        .flatten()
}

/// What to add to a 401 from the cluster: the `RELIABURGER_*` variables
/// that override the saved context (all those set, when there's none), named
/// as the likely cause (#2595). `None` when none are, or in a process that
/// never called [`record_environment`].
pub fn auth_failure_hint() -> Option<String> {
    ENVIRONMENT.get()?.auth_hint.clone()
}

/// Which `RELIABURGER_*` variables override the saved context, for
/// `relish wtf`. `None` in a process that never called
/// [`record_environment`].
pub fn context_overrides() -> Option<super::overrides::ContextOverrides> {
    Some(ENVIRONMENT.get()?.overrides.clone())
}

/// Resolve the auth token: the `--token` flag takes precedence over the
/// `RELIABURGER_TOKEN` environment variable, and either over the read-only
/// token `relish mcp` made for itself.
pub(crate) fn resolve_token() -> Option<String> {
    explicit_token().or_else(mcp_token)
}

/// The token the user gave: `--token`, else `RELIABURGER_TOKEN`.
fn explicit_token() -> Option<String> {
    pick_token(CLI_TOKEN.get(), std::env::var("RELIABURGER_TOKEN").ok())
}

/// Resolve the Bun API endpoint: `--endpoint`, then
/// `RELIABURGER_ENDPOINT`, then the ordinary local default.
fn resolve_endpoint() -> Option<String> {
    CLI_ENDPOINT.get().cloned().flatten()
}

/// Whether `--endpoint` or `RELIABURGER_ENDPOINT` chose the node, rather than
/// the saved context or the local default.
pub fn endpoint_overridden() -> bool {
    resolve_endpoint().is_some()
}

/// Where the bearer token a command sends comes from, which is what `relish`
/// knows about its role without asking the cluster.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenOrigin {
    /// `--token` or `RELIABURGER_TOKEN`: any role, which only the cluster
    /// knows.
    Explicit,
    /// The managed local context's own token. `relish setup` saves the
    /// cluster's admin token there, so its role is admin.
    ContextAdmin,
    /// No token at all.
    Absent,
}

/// Where the token [`BunClient::default_local`] sends comes from.
///
/// It reads the flags, the environment and the local context file, and never
/// the network. An explicit `--endpoint` gets the context's token only when
/// it names one of the context's nodes (#2595), so with no explicit token
/// any other endpoint gets no token at all.
pub fn token_origin() -> TokenOrigin {
    if explicit_token().is_some() {
        return TokenOrigin::Explicit;
    }
    match (saved_context(), resolve_endpoint()) {
        (Some(context), Some(endpoint)) if context.lists_endpoint(&endpoint) => {
            TokenOrigin::ContextAdmin
        }
        (Some(_), None) => TokenOrigin::ContextAdmin,
        _ => TokenOrigin::Absent,
    }
}

/// What the cluster says a token may do, as far as telling admin from the
/// rest goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenAccess {
    /// An admin token.
    Admin,
    /// A valid token with a lesser role (deployer or read-only).
    Lesser,
    /// The cluster rejected it: unknown, expired or revoked (401).
    Rejected,
}

/// Precedence rule for [`resolve_token`], split out to be testable without the
/// process-global flag and environment. A present `--token` flag wins;
/// otherwise fall back to the environment value, unless it's blank.
fn pick_token(cli_flag: Option<&Option<String>>, env: Option<String>) -> Option<String> {
    match cli_flag {
        Some(Some(t)) => Some(t.clone()),
        _ => unless_blank(env),
    }
}

/// Precedence rule for [`resolve_endpoint`], kept pure for unit tests.
fn pick_endpoint(cli_flag: Option<&Option<String>>, env: Option<String>) -> Option<String> {
    match cli_flag {
        Some(Some(endpoint)) => Some(endpoint.clone()),
        _ => unless_blank(env),
    }
}

/// An environment value, or `None` when it's empty or only whitespace.
///
/// An MCP Bundle client passes an optional setting the user left blank as
/// an empty variable (#1695). Blank means "not set", so `relish` falls back
/// to the current context instead of refusing an empty URL or sending an
/// empty bearer in place of the context's own token.
fn unless_blank(value: Option<String>) -> Option<String> {
    value.filter(|value| !value.trim().is_empty())
}

/// Validate an operator-supplied Bun API base URL.
///
/// HTTPS is required off-host so bearer tokens and API responses never cross
/// a network in plaintext. IP-literal loopback HTTP remains available for
/// standalone development. User-info is rejected because embedding
/// credentials in URLs leaks them through shell history, process listings and
/// logs.
///
/// ```
/// use reliaburger::relish::client::{validate_endpoint, EndpointError};
///
/// validate_endpoint("https://bun.example:9117").expect("remote HTTPS endpoint");
/// validate_endpoint("http://127.0.0.1:9117").expect("local development endpoint");
/// assert!(matches!(
///     validate_endpoint("http://bun.example:9117"),
///     Err(EndpointError::RemotePlaintext)
/// ));
/// ```
///
/// This checks the URL only; it does not open a connection, authenticate a
/// caller or establish that the node is healthy.
pub fn validate_endpoint(value: &str) -> Result<(), EndpointError> {
    let parsed = url::Url::parse(value)?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(EndpointError::Credentials);
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err(EndpointError::QueryOrFragment);
    }
    match parsed.scheme() {
        "https" => Ok(()),
        "http" => {
            let host = parsed.host().ok_or(EndpointError::MissingHost)?;
            let loopback = match host {
                // Keep the bootstrap boundary free of DNS/hosts-file TOCTOU:
                // plaintext is for IP-literal loopback only.
                url::Host::Domain(_) => false,
                url::Host::Ipv4(address) => address.is_loopback(),
                url::Host::Ipv6(address) => address.is_loopback(),
            };
            if loopback {
                Ok(())
            } else {
                Err(EndpointError::RemotePlaintext)
            }
        }
        _ => Err(EndpointError::UnsupportedScheme),
    }
}

impl BunClient {
    /// Create a client pointing at the given base URL, attaching the resolved
    /// auth token (`--token` flag or `RELIABURGER_TOKEN`) to every request.
    pub fn new(base_url: &str) -> Self {
        Self::new_with_token(base_url, resolve_token().as_deref())
    }

    /// Create a client with an explicit token (or none). Used by tests; `new`
    /// resolves the token from the flag/env instead.
    pub fn new_with_token(base_url: &str, token: Option<&str>) -> Self {
        let ca_pem = match resolve_ca_cert() {
            None => None,
            // BLOCKING-OK: relish CLI: a one-shot read of the `--ca-cert` file before the command does anything long-lived, as the old `map(std::fs::read)` was
            Some(path) => match std::fs::read(&path) {
                Ok(pem) => Some(pem),
                Err(error) => {
                    return Self::unusable(
                        base_url,
                        token,
                        format!("can't read the CA certificate {}: {error}", path.display()),
                    );
                }
            },
        };
        Self::build(base_url, token, ca_pem.as_deref())
    }

    /// Create a client pinned to an explicit cluster CA, validating configuration
    /// before any request can send credentials.
    pub fn new_with_ca(
        base_url: &str,
        token: Option<&str>,
        ca_pem: &[u8],
    ) -> Result<Self, RelishError> {
        let client = Self::build(base_url, token, Some(ca_pem));
        client.http()?;
        Ok(client)
    }

    /// A client every request through which fails with `reason`, so a
    /// broken configuration surfaces when the command first talks to the
    /// agent.
    fn unusable(base_url: &str, token: Option<&str>, reason: String) -> Self {
        Self::unusable_because(base_url, token, Unusable::Config(reason))
    }

    /// A client every request through which fails because of `why`.
    fn unusable_because(base_url: &str, token: Option<&str>, why: Unusable) -> Self {
        Self {
            base_url: base_url.trim_end_matches('/').to_string(),
            client: Err(why.clone()),
            stream_client: Err(why),
            timeouts: ClientTimeouts::default(),
            websocket_tls: None,
            ca_pem: None,
            service_endpoints: None,
            break_lease: false,
            token: token.map(str::to_string),
        }
    }

    fn build(base_url: &str, token: Option<&str>, ca_pem: Option<&[u8]>) -> Self {
        Self::build_with_timeouts(base_url, token, ca_pem, ClientTimeouts::default())
    }

    fn build_with_timeouts(
        base_url: &str,
        token: Option<&str>,
        ca_pem: Option<&[u8]>,
        timeouts: ClientTimeouts,
    ) -> Self {
        let tls = cluster_tls(ca_pem);
        let websocket_tls = tls.clone().ok().flatten();
        // Ordinary requests answer in one go, so a total deadline bounds them.
        let client = tls
            .clone()
            .and_then(|tls| http_client(token, tls, |builder| builder.timeout(timeouts.request)))
            .map_err(Unusable::Config);
        // A followed log or a deploy's progress stream runs for as long as
        // the work behind it does, so its client has no deadline; `StreamBody`
        // ends it on silence (the agent sends an SSE keep-alive every 15 s)
        // or, for a deploy, at `deploy_stream`.
        let stream_client = tls
            .and_then(|tls| http_client(token, tls, |builder| builder))
            .map_err(Unusable::Config);
        Self {
            base_url: base_url.trim_end_matches('/').to_string(),
            client,
            stream_client,
            timeouts,
            websocket_tls,
            ca_pem: ca_pem.map(<[u8]>::to_vec),
            service_endpoints: None,
            break_lease: false,
            token: token.map(str::to_string),
        }
    }

    /// Get the base URL.
    /// The scheme this client addresses the agent by, `"http"` or `"https"`.
    ///
    /// The Pickle registry is a second listener on the same host, and it
    /// gains TLS under the same condition the agent API does (the node
    /// holding an mTLS identity), so this is how the CLI knows whether to
    /// address the registry as https when uploading a build context (O2).
    pub fn scheme(&self) -> &'static str {
        if self.base_url.starts_with("https://") {
            "https"
        } else {
            "http"
        }
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Whether this client sends a bearer token with each request.
    pub fn sends_token(&self) -> bool {
        self.token.is_some()
    }

    /// The cluster CA this client pins, PEM, when it has one. `relish gym
    /// run` hands it to the solver, which never gets the user's token.
    pub fn ca_pem(&self) -> Option<&[u8]> {
        self.ca_pem.as_deref()
    }

    /// Address another node with the same authenticated, CA-pinned HTTP
    /// client. Cluster fan-out must not silently lose the caller's bearer or
    /// replace its trust roots while changing only the authority.
    pub(crate) fn with_base_url(&self, base_url: &str) -> Self {
        Self {
            base_url: base_url.trim_end_matches('/').to_string(),
            client: self.client.clone(),
            stream_client: self.stream_client.clone(),
            timeouts: self.timeouts,
            websocket_tls: self.websocket_tls.clone(),
            ca_pem: self.ca_pem.clone(),
            service_endpoints: None,
            break_lease: self.break_lease,
            token: self.token.clone(),
        }
    }

    /// Address one discovered node using its API endpoint and this client's identity.
    ///
    /// Gossip addresses and the entry node's port are not API-address evidence.
    pub fn for_node(&self, node: &NodeStatus) -> Result<Self, RelishError> {
        let address = node
            .api_address
            .filter(|address| address.port() != 0 && !address.ip().is_unspecified())
            .ok_or_else(|| RelishError::ApiError {
                status: 0,
                body: format!(
                    "node {} has no usable advertised API endpoint",
                    node.node_id
                ),
            })?;
        let endpoint = format!("{}://{address}", self.scheme());
        validate_endpoint(&endpoint).map_err(|error| RelishError::ApiError {
            status: 0,
            body: format!("node {} API endpoint is invalid: {error}", node.node_id),
        })?;
        Ok(self.with_base_url(&endpoint))
    }

    /// Address one node through this entry node's relay
    /// (`/v1/nodes/{node}/relay/...`), with this client's credential.
    ///
    /// The entry node reaches its peers on the cluster network even when the
    /// caller can't, as on a laptop behind Lima's user-mode network. The
    /// relay forwards only the per-node reads `wtf` and `path` need, and the
    /// target repeats every check against the caller's own credential.
    pub fn via_node(&self, node_id: &str) -> Result<Self, RelishError> {
        let valid = !node_id.is_empty()
            && node_id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte));
        if !valid {
            return Err(RelishError::ApiError {
                status: 0,
                body: format!("node name {node_id:?} can't be used in a relay path"),
            });
        }
        Ok(self.with_base_url(&format!("{}/v1/nodes/{node_id}/relay", self.base_url)))
    }

    /// Use another bearer credential with this connection's existing trust roots and forwards.
    /// The same client, asking its app writes (apply, stop, delete,
    /// rollback, release) to break any agent lease in their way: the
    /// `x-reliaburger-break-lease` header (#1686).
    pub fn breaking_leases(mut self, break_lease: bool) -> Self {
        self.break_lease = break_lease;
        self
    }

    /// `request` with the break-lease header, when this client asks for it.
    fn lease_header(&self, request: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        if self.break_lease {
            request.header(crate::bun::lease_fence::BREAK_LEASE_HEADER, "acknowledged")
        } else {
            request
        }
    }

    pub fn with_token(&self, token: &str) -> Self {
        let mut client = Self::build(&self.base_url, Some(token), self.ca_pem.as_deref());
        client.service_endpoints = self.service_endpoints.clone();
        client
    }

    /// Declare the host forwards owned by this managed connection. Missing
    /// forwards remain unavailable instead of falling back to guest addresses.
    pub fn with_service_endpoints(
        mut self,
        endpoints: crate::bun::capabilities::ServiceEndpoints,
    ) -> Self {
        self.service_endpoints = Some(endpoints);
        self
    }

    /// Public trust anchors configured for this cluster client.
    pub(crate) fn cluster_ca_pem(&self) -> Option<&[u8]> {
        self.ca_pem.as_deref()
    }

    /// Build a separate workload client with normal hostname verification and
    /// the cluster CA, without the API bearer or client identity.
    pub fn workload_http_builder(&self) -> Result<reqwest::ClientBuilder, String> {
        self.http().map_err(|error| error.to_string())?;
        let mut builder = crate::http_client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(std::time::Duration::from_secs(3));
        if let Some(pem) = &self.ca_pem {
            for certificate in CertificateDer::pem_slice_iter(pem) {
                let certificate = certificate.map_err(|error| error.to_string())?;
                builder = builder.add_root_certificate(
                    reqwest::Certificate::from_der(&certificate)
                        .map_err(|error| error.to_string())?,
                );
            }
        }
        Ok(builder)
    }

    /// Address a declared Pickle endpoint with control-plane credentials. Remote
    /// plaintext and credentials embedded in URLs are refused before sending.
    pub fn registry_http_client(&self, endpoint: &str) -> Result<reqwest::Client, String> {
        validate_endpoint(endpoint).map_err(|error| error.to_string())?;
        let client = Self::build(endpoint, self.token.as_deref(), self.ca_pem.as_deref());
        client.http().cloned().map_err(|error| error.to_string())
    }

    /// The underlying HTTP client, pre-configured with the resolved bearer
    /// token and cluster-CA trust. Used for requests to an explicit URL that
    /// isn't relative to `base_url` — e.g. a Pickle registry `/v2` upload on a
    /// different port (M21) — so they, too, are authenticated and TLS-trusting.
    /// Invalid client configuration returns an error before any request is sent.
    pub fn http(&self) -> Result<&reqwest::Client, RelishError> {
        self.client.as_ref().map_err(Unusable::error)
    }

    /// The HTTP client for a response that streams for as long as the work
    /// behind it runs (a followed log, a deploy's progress). Send through
    /// [`Self::start_stream`] and read through [`StreamBody`], which apply
    /// the deadlines.
    fn streaming_http(&self) -> Result<&reqwest::Client, RelishError> {
        self.stream_client.as_ref().map_err(Unusable::error)
    }

    /// Send a request whose answer streams. The work before the first byte
    /// (binding images, a job's apply) gets the ordinary request deadline.
    async fn start_stream(
        &self,
        request: reqwest::RequestBuilder,
    ) -> Result<reqwest::Response, RelishError> {
        tokio::time::timeout(self.timeouts.request, request.send())
            .await
            .map_err(|_| RelishError::RequestTimeout)?
            .map_err(classify_error)
    }

    /// A streamed body that ends on a silence, and for a deploy at the
    /// deploy deadline.
    fn stream_body(&self, response: reqwest::Response, deploy: bool) -> StreamBody {
        StreamBody {
            response,
            idle: self.timeouts.stream_idle,
            deadline: deploy.then(|| {
                (
                    tokio::time::Instant::now() + self.timeouts.deploy_stream,
                    self.timeouts.deploy_stream,
                )
            }),
        }
    }

    /// [`default_local`](Self::default_local), read off the runtime: the
    /// context file and the cluster CA are files, and `relish mcp`, which
    /// serves the agent commands, is long-lived and answers calls side by
    /// side. Every `relish agent` command starts here.
    pub async fn local() -> Self {
        tokio::task::spawn_blocking(Self::default_local)
            .await
            .unwrap_or_else(|error| {
                Self::unusable(
                    "https://127.0.0.1:19117",
                    None,
                    format!("failed to read the local context: {error}"),
                )
            })
    }

    /// Create a client pointing at the default local agent. Uses HTTPS when a
    /// cluster CA cert is configured (`--ca-cert` / `RELIABURGER_CA_CERT`). An
    /// explicit `--endpoint` / `RELIABURGER_ENDPOINT` replaces the whole URL.
    /// When it names one of the saved context's nodes, the context's token
    /// and CA go with it, unless a flag or variable gives its own; any other
    /// endpoint never gets them, so a token only goes to the cluster that
    /// issued it (#2595). Otherwise a managed context takes precedence over
    /// the ordinary localhost default.
    pub fn default_local() -> Self {
        if let Some(endpoint) = resolve_endpoint() {
            // BLOCKING-OK: relish CLI: a one-shot read of the local context before the command does anything long-lived; the agent commands, which `relish mcp` serves, call it off the runtime through `BunClient::local`
            let context = saved_context();
            if let Some(context) = context.filter(|context| context.lists_endpoint(&endpoint)) {
                return context
                    .client_at(
                        &endpoint,
                        resolve_token().as_deref(),
                        resolve_ca_cert().as_deref(),
                    )
                    .unwrap_or_else(|error| Self::unusable(&endpoint, None, error.to_string()));
            }
            let client = Self::new(&endpoint);
            // An explicit endpoint picks the node; the managed context's host
            // forwards still describe how this host reaches the cluster's
            // registry and ingress, when it is the same cluster.
            // BLOCKING-OK: relish CLI: a one-shot read of the local context before the command does anything long-lived; the agent commands, which `relish mcp` serves, call it off the runtime through `BunClient::local`
            let forwards = super::local_context::default_path()
                .and_then(|path| super::local_context::LocalContext::load(&path))
                .ok()
                .flatten()
                .and_then(|context| context.forwards_for_ca(client.ca_pem.as_deref()));
            return match forwards {
                Some(forwards) => client.with_service_endpoints(forwards),
                None => client,
            };
        }
        // BLOCKING-OK: relish CLI: a one-shot read of the local context before the command does anything long-lived; the agent commands, which `relish mcp` serves, call it off the runtime through `BunClient::local`
        let path = super::local_context::default_path();
        // BLOCKING-OK: relish CLI: the same one-shot read of the local context, from the path above
        let context = path
            .as_ref()
            .map_err(|error| RelishError::InitFailed(error.to_string()))
            .and_then(|path| super::local_context::LocalContext::load(path));
        match context {
            Ok(Some(context)) => {
                let connected = context.connect(
                    resolve_token().as_deref(),
                    resolve_ca_cert().as_deref(),
                    super::local_context::probe_endpoint,
                );
                return match connected {
                    Ok((client, choice)) => {
                        Self::report_fallover(&context, &choice, path.ok().as_deref());
                        client
                    }
                    Err(RelishError::NoEndpointAnswered { attempts }) => Self::unusable_because(
                        &context.endpoint,
                        None,
                        Unusable::NoEndpointAnswered(attempts),
                    ),
                    Err(error) => Self::unusable(&context.endpoint, None, error.to_string()),
                };
            }
            Err(error) => {
                return Self::unusable("https://127.0.0.1:19117", None, error.to_string());
            }
            Ok(None) => {}
        }
        let scheme = if resolve_ca_cert().is_some() {
            "https"
        } else {
            "http"
        };
        Self::new(&format!("{scheme}://127.0.0.1:9117"))
    }

    /// Say which node answered when the ones tried before it didn't, and
    /// remember it in the context at `path` so the next command asks it
    /// first (#2241). Remembering is best effort: a busy or unwritable
    /// context only costs the next command the same wait.
    pub(crate) fn report_fallover(
        context: &super::local_context::LocalContext,
        choice: &super::local_context::EndpointChoice,
        path: Option<&std::path::Path>,
    ) {
        for skipped in &choice.passed_over {
            eprintln!(
                "warning: {} didn't answer ({}); trying the cluster's next node",
                skipped.endpoint, skipped.cause
            );
        }
        if !choice.passed_over.is_empty() {
            eprintln!("relish is using {}", choice.endpoint);
        }
        if let Some(path) = path {
            let _ = context.remember_answered(path, &choice.endpoint);
        }
    }

    /// Check if the agent is reachable.
    ///
    /// Uses a short timeout (5 seconds) — if the health endpoint
    /// doesn't respond quickly, the agent is effectively unreachable.
    pub async fn health(&self) -> Result<(), RelishError> {
        let url = format!("{}/v1/health", self.base_url);
        let mut response = self
            .http()?
            .get(&url)
            .timeout(std::time::Duration::from_secs(5))
            .send()
            .await
            .map_err(|error| unreachable(&error))?;
        let status = response.status().as_u16();
        if !response.status().is_success() {
            return Err(RelishError::ApiError {
                status,
                body: "bun liveness check failed".to_string(),
            });
        }
        // Keep an unrelated service's response from exhausting the CLI's memory.
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(classify_error)? {
            if body.len().saturating_add(chunk.len()) > 4096 {
                return Err(RelishError::ApiError {
                    status,
                    body: "invalid bun liveness response".to_string(),
                });
            }
            body.extend_from_slice(&chunk);
        }
        let json: serde_json::Value =
            serde_json::from_slice(&body).map_err(|_| RelishError::ApiError {
                status,
                body: "invalid bun liveness response".to_string(),
            })?;
        if json["status"] != "ok" {
            return Err(RelishError::ApiError {
                status,
                body: "bun is not live".to_string(),
            });
        }
        Ok(())
    }

    /// Read authenticated critical-subsystem readiness; liveness alone is insufficient.
    pub async fn readiness(
        &self,
    ) -> Result<crate::bun::readiness::NodeReadinessEvidence, RelishError> {
        self.get_typed_json("/v1/readiness").await
    }

    /// Deploy workloads from a config, streaming progress to stderr.
    ///
    /// The agent returns Server-Sent Events. Each `data:` line
    /// contains a JSON `ApplyEvent`. Progress events are printed to
    /// stderr as they arrive; the final `Complete` event is returned
    /// as an `ApplyResult`.
    pub async fn apply(&self, config: &Config) -> Result<ApplyResult, RelishError> {
        self.apply_request(config, None, false, false).await
    }

    /// Deploy apps under a server-owned Phase 15 resource lease.
    pub async fn apply_with_lease(
        &self,
        config: &Config,
        lease_id: &str,
    ) -> Result<ApplyResult, RelishError> {
        self.apply_request(config, Some(lease_id), false, false)
            .await
    }

    /// Deploy a deliberately saturating app under both lease and capacity policy.
    pub async fn apply_capacity_with_lease(
        &self,
        config: &Config,
        lease_id: &str,
    ) -> Result<ApplyResult, RelishError> {
        self.apply_request(config, Some(lease_id), true, false)
            .await
    }

    /// Explicitly admit fresh runs of a manifest's jobs.
    pub async fn apply_rerunning_jobs(&self, config: &Config) -> Result<ApplyResult, RelishError> {
        crate::bun::job_apply::validate_rerun(config).map_err(|error| RelishError::ApiError {
            status: 400,
            body: error.into(),
        })?;
        self.apply_request(config, None, false, true).await
    }

    async fn apply_request(
        &self,
        config: &Config,
        lease_id: Option<&str>,
        capacity_probe: bool,
        rerun_jobs: bool,
    ) -> Result<ApplyResult, RelishError> {
        let url = format!("{}/v1/apply", self.base_url);
        let toml_str = toml::to_string_pretty(config).map_err(|e| RelishError::ApiError {
            status: 0,
            body: format!("failed to serialise config: {e}"),
        })?;

        let mut request = self.lease_header(self.streaming_http()?.post(&url).body(toml_str));
        if rerun_jobs {
            request = request.header("x-reliaburger-rerun-jobs", "acknowledged");
        }
        if let Some(lease_id) = lease_id {
            request = request.header("x-reliaburger-test-lease", lease_id);
        }
        if capacity_probe {
            request = request.header("x-reliaburger-capacity-probe", "acknowledged");
        }
        let response = self.start_stream(request).await?;

        let status = response.status().as_u16();
        if !response.status().is_success() {
            let body = response.text().await.unwrap_or_default();
            if capacity_probe
                && status == 422
                && let Ok(refusal) =
                    serde_json::from_str::<crate::cluster::capacity::SchedulingRefusal>(&body)
            {
                return Err(RelishError::SchedulingRejected(refusal.error));
            }
            if status == 422
                && let Ok(refusal) =
                    serde_json::from_str::<crate::bun::api::apply::PolicyRefusal>(&body)
            {
                for warning in &refusal.policy_warnings {
                    eprintln!("warning: {warning}");
                }
                return Err(RelishError::PolicyDenied {
                    denials: refusal.policy_denials,
                });
            }
            return Err(RelishError::ApiError { status, body });
        }

        // Read the SSE stream
        let mut stream = self.stream_body(response, true);
        let mut buffer = Vec::new();
        let mut result = None;

        while let Some(chunk) = stream.next().await {
            let bytes = chunk?;
            buffer.extend_from_slice(&bytes);

            // Decode only complete frames: a UTF-8 character can span network chunks.
            while let Some(event_end) = buffer.windows(2).position(|pair| pair == b"\n\n") {
                let event_text = String::from_utf8_lossy(&buffer[..event_end]).into_owned();
                buffer.drain(..event_end + 2);

                if let Some(data) = event_text
                    .lines()
                    .find_map(|line| line.strip_prefix("data:"))
                    && let Ok(event) = serde_json::from_str::<ApplyEvent>(data.trim())
                {
                    match &event {
                        ApplyEvent::Accepted { operation_id } => {
                            eprintln!("  operation {operation_id}");
                        }
                        ApplyEvent::Progress { message } => {
                            eprintln!("  {message}");
                        }
                        ApplyEvent::InstanceCreated { id, app } => {
                            eprintln!("  created {id} ({app})");
                        }
                        // The error that follows carries the same reason.
                        ApplyEvent::RolloutAborted {
                            app, rolled_back, ..
                        } => {
                            let outcome = if *rolled_back {
                                "rolled back"
                            } else {
                                "halted"
                            };
                            eprintln!("  rollout of {app} {outcome}");
                        }
                        ApplyEvent::Complete { created, instances } => {
                            result = Some(ApplyResult {
                                created: *created,
                                instances: instances.clone(),
                            });
                        }
                        ApplyEvent::Error { message, status } => {
                            return Err(stream_error(message.clone(), *status));
                        }
                    }
                }
            }
        }

        // Check for any remaining data in the buffer
        if let Some(data) = String::from_utf8_lossy(&buffer)
            .lines()
            .find_map(|line| line.strip_prefix("data:"))
            && let Ok(event) = serde_json::from_str::<ApplyEvent>(data.trim())
        {
            match event {
                ApplyEvent::Complete { created, instances } => {
                    result = Some(ApplyResult { created, instances });
                }
                ApplyEvent::Error { message, status } => {
                    return Err(stream_error(message, status));
                }
                _ => {}
            }
        }

        result.ok_or_else(|| RelishError::ApiError {
            status: 0,
            body: "stream ended without a Complete event".to_string(),
        })
    }

    /// Roll an app back to its previous successful spec (X3).
    ///
    /// The server streams deploy progress as SSE; we drain it, surfacing
    /// any error, and return once the stream closes.
    pub async fn rollback(&self, app: &str, namespace: &str) -> Result<(), RelishError> {
        self.rollback_with_force(app, namespace, false).await
    }

    /// [`rollback`](Self::rollback), with `force` to roll back an app that
    /// GitOps manages (#693); the next sync puts back what git declares.
    pub async fn rollback_with_force(
        &self,
        app: &str,
        namespace: &str,
        force: bool,
    ) -> Result<(), RelishError> {
        let url = format!(
            "{}{}{}",
            self.base_url,
            app_path("/v1/rollback", app, namespace)?,
            force_query(force)
        );
        let response = self
            .start_stream(self.lease_header(self.streaming_http()?.post(&url)))
            .await?;
        self.follow_apply_events(response).await
    }

    /// Set an app's replica count (`POST /v1/scale/{app}/{namespace}`),
    /// printing the leader's progress on stderr as an apply does. With
    /// `current_replicas`, the scale is refused if the app has another
    /// count now; with `force`, it changes an app GitOps manages.
    pub async fn scale(
        &self,
        app: &str,
        namespace: &str,
        replicas: u32,
        current_replicas: Option<u32>,
        force: bool,
    ) -> Result<(), RelishError> {
        let url = format!(
            "{}{}{}",
            self.base_url,
            app_path("/v1/scale", app, namespace)?,
            force_query(force)
        );
        let mut body = serde_json::json!({ "replicas": replicas });
        if let Some(current) = current_replicas {
            body["current_replicas"] = current.into();
        }
        let response = self
            .start_stream(self.lease_header(self.streaming_http()?.post(&url).json(&body)))
            .await?;
        self.follow_apply_events(response).await
    }

    /// Set and unset an app's environment variables (#2858): the leader
    /// makes the change to the spec it holds and applies it as a deploy.
    /// Progress streams to stderr, as an apply's does.
    pub async fn set_env(
        &self,
        app: &str,
        namespace: &str,
        set: &std::collections::BTreeMap<String, String>,
        unset: &[String],
        force: bool,
    ) -> Result<(), RelishError> {
        let url = format!(
            "{}{}{}",
            self.base_url,
            app_path("/v1/env", app, namespace)?,
            force_query(force)
        );
        let body = serde_json::json!({ "set": set, "unset": unset });
        let response = self
            .start_stream(self.lease_header(self.streaming_http()?.post(&url).json(&body)))
            .await?;
        self.follow_apply_events(response).await
    }

    /// Read an apply-shaped progress stream to its end: progress on stderr,
    /// and the first error as the result.
    async fn follow_apply_events(&self, response: reqwest::Response) -> Result<(), RelishError> {
        let status = response.status().as_u16();
        if !response.status().is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(RelishError::ApiError { status, body });
        }

        let mut stream = self.stream_body(response, true);
        let mut buffer = Vec::new();
        while let Some(chunk) = stream.next().await {
            let bytes = chunk?;
            buffer.extend_from_slice(&bytes);
            while let Some(end) = buffer.windows(2).position(|pair| pair == b"\n\n") {
                let event_text = String::from_utf8_lossy(&buffer[..end]).into_owned();
                buffer.drain(..end + 2);
                if let Some(data) = event_text.lines().find_map(|l| l.strip_prefix("data:"))
                    && let Ok(event) = serde_json::from_str::<ApplyEvent>(data.trim())
                {
                    match event {
                        ApplyEvent::Progress { message } => eprintln!("  {message}"),
                        ApplyEvent::Error { message, status } => {
                            return Err(stream_error(message, status));
                        }
                        _ => {}
                    }
                }
            }
        }
        Ok(())
    }

    /// Read every reachable cluster member, failing if the result is incomplete.
    pub async fn cluster_status(
        &self,
    ) -> Result<Vec<crate::bun::agent::ClusterInstanceStatus>, RelishError> {
        self.get_typed_json("/v1/status?cluster=true").await
    }

    /// Get status of all instances.
    pub async fn status(&self) -> Result<Vec<InstanceStatus>, RelishError> {
        let url = format!("{}/v1/status", self.base_url);
        let response = self
            .http()?
            .get(&url)
            .send()
            .await
            .map_err(classify_error)?;

        let status = response.status().as_u16();
        if !response.status().is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(RelishError::ApiError { status, body });
        }

        let statuses: Vec<InstanceStatus> =
            response.json().await.map_err(|e| RelishError::ApiError {
                status: 0,
                body: format!("failed to parse response: {e}"),
            })?;

        Ok(statuses)
    }

    /// List validated alert statuses; missing or malformed evidence is an error.
    pub async fn alerts(&self) -> Result<Vec<crate::mayo::alert::AlertStatus>, RelishError> {
        let response: crate::mayo::alert::AlertsResponse =
            self.get_typed_json("/v1/alerts").await?;
        Ok(response.alerts)
    }

    /// List every node's run-to-completion workload instances, each with
    /// its node, plus a warning per node that didn't answer.
    pub async fn jobs(&self) -> Result<crate::bun::cluster_view::ClusterJobs, RelishError> {
        self.get_typed_json("/v1/jobs?cluster=true").await
    }

    /// Fetch the newest `limit` events across the cluster, oldest first,
    /// plus a warning per node that didn't answer.
    pub async fn events(
        &self,
        limit: usize,
    ) -> Result<crate::bun::cluster_view::ClusterEvents, RelishError> {
        self.get_typed_json(&format!("/v1/events?limit={limit}"))
            .await
    }

    /// Fetch the newest events across the cluster that match `filter`,
    /// oldest first, plus a warning per node that didn't answer.
    pub async fn events_matching(
        &self,
        filter: &super::events_cmd::EventsFilter,
    ) -> Result<crate::bun::cluster_view::ClusterEvents, RelishError> {
        self.get_typed_json(&filter.path()).await
    }

    /// Fetch the newest `limit` events recorded by the node this client
    /// talks to, and no other.
    pub async fn node_events(
        &self,
        limit: usize,
    ) -> Result<Vec<crate::bun::events::ClusterEvent>, RelishError> {
        let view: crate::bun::cluster_view::ClusterEvents = self
            .get_typed_json(&format!("/v1/events?limit={limit}&local=true"))
            .await?;
        Ok(view.events)
    }

    /// Read the audit log: the newest records matching `filter`, oldest
    /// first, from the node this client talks to or, with `cluster`, from
    /// every live node.
    pub async fn audit(
        &self,
        filter: &crate::bun::audit::AuditFilter,
        cluster: bool,
    ) -> Result<crate::bun::audit::AuditListing, RelishError> {
        self.get_typed_json(&audit_path(filter, cluster)).await
    }

    /// Ask a node what it has wired up (Phase 15).
    ///
    /// The test runner, `wtf` and `bench` all consult this before deciding
    /// whether a check is meaningful, so that an absent subsystem reports as
    /// skipped rather than as a mysterious failure.
    ///
    /// The node may run a later release than this `relish`, which is how
    /// every rolling upgrade starts. What its report names that this
    /// binary doesn't know is left out
    /// ([`read_report`](crate::bun::capabilities::read_report)). That's
    /// right for a command that only looks. One that changes the cluster
    /// after consulting the policy calls
    /// [`capabilities_for_change`](Self::capabilities_for_change).
    pub async fn capabilities(
        &self,
    ) -> Result<crate::bun::capabilities::ClusterCapabilities, RelishError> {
        Ok(self.capabilities_read().await?.report)
    }

    /// [`capabilities`](Self::capabilities), with what was left out.
    pub async fn capabilities_read(
        &self,
    ) -> Result<crate::bun::capabilities::ReadReport, RelishError> {
        let mut read = self.node_report().await?;
        if let Some(endpoints) = &self.service_endpoints {
            read.report.service_endpoints = endpoints.clone();
        }
        Ok(read)
    }

    /// The node's capabilities, for a command that is about to test, break
    /// or load the cluster and decides how far to go from `test_policy`.
    ///
    /// If that policy has a field this binary doesn't know, the field may
    /// be a restriction, and a policy read without it looks more
    /// permissive than the one the node wrote. So this refuses with
    /// [`RelishError::UnreadTestPolicy`], and the caller must call it
    /// before its first change. The node enforces its own policy on every
    /// request regardless; this is the second guard, not the only one.
    ///
    /// An unread capability, operation or endpoint doesn't refuse: without
    /// it the command can only conclude it may do less.
    pub async fn capabilities_for_change(
        &self,
    ) -> Result<crate::bun::capabilities::ClusterCapabilities, RelishError> {
        let read = self.capabilities_read().await?;
        let fields = read.unread_policy_fields();
        if !fields.is_empty() {
            return Err(RelishError::UnreadTestPolicy(UnreadTestPolicy {
                node_id: read.report.node_id,
                node_version: read.report.version,
                fields,
            }));
        }
        Ok(read.report)
    }

    async fn node_report(&self) -> Result<crate::bun::capabilities::ReadReport, RelishError> {
        let document = self.get_typed_json("/v1/capabilities").await?;
        crate::bun::capabilities::read_report(document).map_err(unparsed_response)
    }

    /// The registry origin this managed connection declares (a quickstart
    /// host forward such as `https://127.0.0.1:15050`), if any.
    pub fn declared_registry(&self) -> Option<&str> {
        self.service_endpoints.as_ref()?.registry.as_deref()
    }

    /// The node's own capability report, *without* substituting this
    /// connection's declared forwards: the listeners as the node sees them.
    pub async fn capabilities_as_reported(
        &self,
    ) -> Result<crate::bun::capabilities::ClusterCapabilities, RelishError> {
        Ok(self.node_report().await?.report)
    }

    /// Fetch an authenticated, bounded collection from current cluster peers.
    ///
    /// Each entry's report is read as [`capabilities`](Self::capabilities)
    /// reads one, and what this binary left out is in the entry's `unread`
    /// ([`read_cluster_report`](crate::bun::capabilities::read_cluster_report)).
    pub async fn cluster_capabilities(
        &self,
    ) -> Result<crate::bun::capabilities::ClusterCapabilityReport, RelishError> {
        let document = self.get_typed_json("/v1/capabilities/cluster").await?;
        crate::bun::capabilities::read_cluster_report(document).map_err(unparsed_response)
    }

    /// Fetch bounded local disk, cgroup and public certificate evidence.
    pub async fn diagnostics(
        &self,
        throttle_window_seconds: u64,
    ) -> Result<crate::bun::diagnostics::LocalDiagnosticSnapshot, RelishError> {
        self.get_typed_json(&format!(
            "/v1/diagnostics?window_seconds={}",
            throttle_window_seconds.clamp(60, 3600)
        ))
        .await
    }

    /// Run the fixed server-side path probe on the node hosting the source
    /// workload.
    pub async fn probe_path(
        &self,
        request: &crate::onion::trace::TraceRequest,
    ) -> Result<crate::onion::trace::TraceResult, RelishError> {
        let response = self
            .http()?
            .post(format!("{}/v1/path", self.base_url))
            .json(request)
            .send()
            .await
            .map_err(classify_error)?;
        parse_typed_response(response).await
    }

    /// Fetch the build this agent runs (`GET /v1/version`).
    pub async fn version(&self) -> Result<AgentVersion, RelishError> {
        self.get_typed_json("/v1/version").await
    }

    /// Whether each app's current spec has finished rolling out, from the
    /// leader (`GET /v1/diagnostics/rollouts`). A node that predates the
    /// read answers 404.
    pub async fn rollouts(
        &self,
    ) -> Result<Vec<crate::bun::diagnostics::RolloutEvidence>, RelishError> {
        self.get_typed_json("/v1/diagnostics/rollouts").await
    }

    /// Fetch one app's spec as the cluster holds it, with its secrets left
    /// out (`GET /v1/apps/{app}/{namespace}/spec`, #1322).
    pub async fn app_spec(
        &self,
        app: &str,
        namespace: &str,
    ) -> Result<crate::bun::spec_read::AppSpecView, RelishError> {
        let app = checked_name(NameKind::App, app)?;
        let namespace = checked_name(NameKind::Namespace, namespace)?;
        self.get_typed_json(&format!("/v1/apps/{app}/{namespace}/spec"))
            .await
    }

    /// Fetch desired application replicas and current scheduler coverage.
    pub async fn desired_apps(
        &self,
    ) -> Result<Vec<crate::bun::diagnostics::DesiredAppEvidence>, RelishError> {
        self.get_typed_json("/v1/diagnostics/apps").await
    }

    /// Fetch the currently deployed resources in plan format
    /// (`GET /v1/apps`), for `--dry-run` diffing.
    pub async fn current_resources(
        &self,
    ) -> Result<Vec<crate::relish::plan::CurrentResource>, RelishError> {
        let rows: Vec<crate::bun::agent::CurrentResourceStatus> =
            self.get_typed_json("/v1/apps").await?;
        Ok(rows
            .into_iter()
            .map(|row| crate::relish::plan::CurrentResource {
                resource: row.resource,
                image: row.image,
                fingerprint: row.fingerprint,
                owner: row.owner,
            })
            .collect())
    }

    /// List the agent's flushed log files (`GET /v1/logs/archive`).
    pub async fn logs_archive(
        &self,
    ) -> Result<crate::ketchup::export::ArchiveListing, RelishError> {
        self.get_typed_json("/v1/logs/archive").await
    }

    /// Start fetching one flushed log file (`GET /v1/logs/archive/{name}`).
    /// The caller reads the body as it arrives. `None` means the file is gone.
    pub async fn logs_archive_file(
        &self,
        name: &str,
    ) -> Result<Option<reqwest::Response>, RelishError> {
        let segment: String = url::form_urlencoded::byte_serialize(name.as_bytes()).collect();
        let response = self
            .http()?
            .get(format!("{}/v1/logs/archive/{segment}", self.base_url))
            .send()
            .await
            .map_err(classify_error)?;
        let status = response.status();
        if status == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(RelishError::ApiError {
                status: status.as_u16(),
                body,
            });
        }
        Ok(Some(response))
    }

    /// Trigger an immediate log export on the agent (`POST /v1/logs/export`).
    ///
    /// The destination is resolved on the agent, with its credentials: a path
    /// on the agent host, `file://`, `s3://` or `gs://`. `relish logs-export`
    /// only sends object-store URLs here; a directory it copies to itself. The
    /// agent names the subdirectory after its own node name.
    pub async fn logs_export(&self, destination: &str) -> Result<LogsExportOutcome, RelishError> {
        let response = self
            .http()?
            .post(format!("{}/v1/logs/export", self.base_url))
            .json(&serde_json::json!({ "destination": destination }))
            .send()
            .await
            .map_err(classify_error)?;
        parse_typed_response(response).await
    }

    /// Fetch structured, cluster-aware recent log entries for one application.
    pub async fn log_entries(
        &self,
        app: &str,
        namespace: &str,
        tail: usize,
        start: u64,
    ) -> Result<crate::ketchup::types::LogQueryResult, RelishError> {
        self.get_typed_json(&format!(
            "{}?tail={tail}&start={start}",
            app_path("/v1/logs/query", app, namespace)?
        ))
        .await
    }

    /// Ask the log store, and only the store, for an app's lines across the
    /// cluster, with `options`' window, tail and filters sent to the server.
    ///
    /// Unlike [`BunClient::log_lines`], this never falls back to a node's
    /// own capture, which can't honour a window (#1515), and it never
    /// swallows an error: an unreachable cluster is an error, not an empty
    /// answer. `relish agent logs` is built on it.
    pub async fn log_query(
        &self,
        app: &str,
        namespace: &str,
        options: &LogOptions,
    ) -> Result<crate::ketchup::types::LogQueryResult, RelishError> {
        let response = self
            .http()?
            .get(format!(
                "{}{}",
                self.base_url,
                app_path("/v1/logs/query", app, namespace)?
            ))
            .query(&options.query_params())
            .send()
            .await
            .map_err(classify_error)?;
        let status = response.status().as_u16();
        if !response.status().is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(RelishError::ApiError { status, body });
        }
        response
            .json()
            .await
            .map_err(|error| RelishError::ApiError {
                status: 0,
                body: format!("failed to parse response: {error}"),
            })
    }

    /// Fetch an app's deploy history from every node, each entry tagged
    /// with its node, plus a warning per node that didn't answer.
    pub async fn deploy_history(
        &self,
        app: &str,
        namespace: &str,
    ) -> Result<crate::bun::cluster_view::ClusterDeployHistory, RelishError> {
        let app = checked_name(NameKind::App, app)?;
        let namespace = checked_name(NameKind::Namespace, namespace)?;
        self.get_typed_json(&format!("/v1/deploys/history/{app}?namespace={namespace}"))
            .await
    }

    /// Fetch live deploy operations and bounded terminal history.
    pub async fn deploy_operations(
        &self,
    ) -> Result<crate::bun::deploy_operations::DeployOperationSnapshot, RelishError> {
        self.get_typed_json("/v1/deploys/operations").await
    }

    /// Request cancellation of a node-local operation; admission is not completion.
    pub async fn cancel_deploy(
        &self,
        operation_id: &str,
    ) -> Result<crate::bun::deploy_operations::DeployOperation, RelishError> {
        let segment: String =
            url::form_urlencoded::byte_serialize(operation_id.as_bytes()).collect();
        let response = self
            .http()?
            .post(format!(
                "{}/v1/deploys/operations/{segment}/cancel",
                self.base_url
            ))
            .send()
            .await
            .map_err(classify_error)?;
        parse_typed_response(response).await
    }

    /// Create a server-owned test resource lease.
    pub async fn create_test_lease(
        &self,
        ttl_seconds: u64,
        namespace: Option<&str>,
    ) -> Result<crate::testkit::lease::TestLease, RelishError> {
        let response = self
            .http()?
            .post(format!("{}/v1/test/leases", self.base_url))
            .json(&serde_json::json!({
                "ttl_seconds": ttl_seconds,
                "namespace": namespace,
            }))
            .send()
            .await
            .map_err(classify_error)?;
        parse_typed_response(response).await
    }

    /// Create a durable job lease on this exact node, even in a cluster.
    pub async fn create_node_job_lease(
        &self,
        ttl_seconds: u64,
    ) -> Result<crate::testkit::lease::TestLease, RelishError> {
        let response = self
            .http()?
            .post(format!("{}/v1/test/leases", self.base_url))
            .json(&serde_json::json!({"ttl_seconds": ttl_seconds, "scope": "node_jobs"}))
            .send()
            .await
            .map_err(classify_error)?;
        parse_typed_response(response).await
    }

    /// Fetch a test resource lease as its owner sees it: its state and its
    /// server-side expiry. A lease whose cleanup has finished is gone, and
    /// the server answers 404.
    pub async fn test_lease(
        &self,
        lease_id: &str,
    ) -> Result<crate::testkit::lease::TestLease, RelishError> {
        self.get_typed_json(&format!("/v1/test/leases/{lease_id}"))
            .await
    }

    /// Renew an active test resource lease as its authenticated owner.
    ///
    /// The node-local job recovery integration test uses this endpoint. The
    /// catalogue runner instead requests a lease covering its bounded case
    /// deadline plus teardown; it does not spawn a background renewal loop.
    pub async fn renew_test_lease(
        &self,
        lease_id: &str,
        ttl_seconds: u64,
    ) -> Result<crate::testkit::lease::TestLease, RelishError> {
        let response = self
            .http()?
            .post(format!("{}/v1/test/leases/{lease_id}/renew", self.base_url))
            .json(&serde_json::json!({ "ttl_seconds": ttl_seconds }))
            .send()
            .await
            .map_err(classify_error)?;
        parse_typed_response(response).await
    }

    /// Release a lease and wait up to [`lease_release_budget`] for
    /// server-confirmed cleanup. An accepted request keeps polling durable
    /// ownership until it disappears. Transient leader unavailability retries
    /// within the same overall deadline.
    pub async fn release_test_lease(&self, lease_id: &str) -> Result<(), RelishError> {
        tokio::time::timeout(lease_release_budget(), async {
            let url = format!("{}/v1/test/leases/{lease_id}", self.base_url);
            let response = loop {
                let response = self
                    .http()?
                    .delete(&url)
                    .send()
                    .await
                    .map_err(classify_error)?;
                if response.status() != reqwest::StatusCode::SERVICE_UNAVAILABLE {
                    break response;
                }
                // Retrying this idempotent mutation preserves its original lease.
                drop(response);
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            };
            match response.status() {
                reqwest::StatusCode::NO_CONTENT => return Ok(()),
                reqwest::StatusCode::ACCEPTED => {}
                status => {
                    return Err(RelishError::ApiError {
                        status: status.as_u16(),
                        body: response.text().await.unwrap_or_default(),
                    });
                }
            }
            loop {
                let response = self
                    .http()?
                    .get(&url)
                    .send()
                    .await
                    .map_err(classify_error)?;
                match response.status() {
                    reqwest::StatusCode::NOT_FOUND => return Ok(()),
                    reqwest::StatusCode::OK | reqwest::StatusCode::SERVICE_UNAVAILABLE => {}
                    status => {
                        return Err(RelishError::ApiError {
                            status: status.as_u16(),
                            body: response.text().await.unwrap_or_default(),
                        });
                    }
                }
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
        })
        .await
        .map_err(|_| RelishError::RequestTimeout)?
    }

    /// Fetch metrics recorded for one app.
    pub async fn app_metrics(
        &self,
        app: &str,
        namespace: &str,
    ) -> Result<crate::mayo::rollup::MetricsQueryResult, RelishError> {
        self.get_typed_json(&app_path("/v1/metrics/app", app, namespace)?)
            .await
    }

    /// Fetch one app's metrics from `start` (unix seconds) on, optionally
    /// one metric by name and only the newest `per_series` samples of each
    /// series. The node answering fans out to every node running the app.
    pub async fn app_metrics_since(
        &self,
        app: &str,
        namespace: &str,
        name: Option<&str>,
        start: u64,
        per_series: Option<u32>,
    ) -> Result<crate::mayo::rollup::MetricsQueryResult, RelishError> {
        let mut query = url::form_urlencoded::Serializer::new(String::new());
        query.append_pair("start", &start.to_string());
        if let Some(name) = name {
            query.append_pair("name", name);
        }
        if let Some(per_series) = per_series {
            query.append_pair("per_series", &per_series.to_string());
        }
        self.get_typed_json(&format!(
            "{}?{}",
            app_path("/v1/metrics/app", app, namespace)?,
            query.finish()
        ))
        .await
    }

    async fn get_typed_json<T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
    ) -> Result<T, RelishError> {
        let response = self
            .http()?
            .get(format!("{}{}", self.base_url, path))
            .send()
            .await
            .map_err(classify_error)?;
        let status = response.status().as_u16();
        if !response.status().is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(RelishError::ApiError { status, body });
        }
        response.json().await.map_err(unparsed_response)
    }

    /// Open a streaming exec session in a running instance of an app
    /// (#710). A refusal keeps its HTTP status: `403` for a token that
    /// can't exec, `404` for an app with no running instance here.
    pub async fn exec_session(
        &self,
        app: &str,
        namespace: &str,
        parameters: &crate::bun::exec_wire::SessionParameters,
    ) -> Result<
        tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
        RelishError,
    > {
        let path = format!(
            "{}?{}",
            app_path("/v1/ws/exec", app, namespace)?,
            parameters.to_query()
        );
        self.ws_connect(&path).await
    }

    /// Open an authenticated WebSocket to an agent path.
    pub async fn ws_connect(
        &self,
        path_and_query: &str,
    ) -> Result<
        tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
        RelishError,
    > {
        self.http()?;
        let scheme = if self.base_url.starts_with("https://") {
            "wss://"
        } else {
            "ws://"
        };
        let authority = self
            .base_url
            .split_once("://")
            .map(|(_, rest)| rest)
            .unwrap_or(&self.base_url);
        let url = format!("{scheme}{authority}{path_and_query}");
        let mut request = url
            .into_client_request()
            .map_err(|error| RelishError::WebSocket(error.to_string()))?;
        if let Some(token) = &self.token {
            let value = format!("Bearer {token}")
                .parse()
                .map_err(|_| RelishError::WebSocket("bad token".to_string()))?;
            request.headers_mut().insert("Authorization", value);
        }
        let _ = crate::tls_provider::ring().install_default();
        let connector = self
            .websocket_tls
            .clone()
            .map(tokio_tungstenite::Connector::Rustls);
        let (stream, _) = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            tokio_tungstenite::connect_async_tls_with_config(request, None, false, connector),
        )
        .await
        .map_err(|_| RelishError::WebSocket("connection timed out".to_string()))?
        .map_err(websocket_refusal)?;
        Ok(stream)
    }

    /// Follow app logs over WebSocket.
    pub async fn ws_logs(
        &self,
        app: &str,
        namespace: &str,
        tail: usize,
    ) -> Result<
        tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
        RelishError,
    > {
        self.ws_connect(&format!(
            "{}?tail={tail}",
            app_path("/v1/ws/logs", app, namespace)?
        ))
        .await
    }

    /// Follow cluster events over WebSocket.
    pub async fn ws_events(
        &self,
    ) -> Result<
        tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
        RelishError,
    > {
        self.ws_connect("/v1/ws/events").await
    }

    /// Where a `relish port-forward` tunnel would go on this node
    /// (`GET /v1/port-forward/{app}/{namespace}`): the instance and its
    /// start, or the node's refusal.
    pub async fn port_forward_target(
        &self,
        app: &str,
        namespace: &str,
        query: &crate::bun::port_forward::ForwardQuery,
    ) -> Result<crate::bun::port_forward::ForwardTarget, RelishError> {
        let path = format!(
            "{}?{}",
            app_path("/v1/port-forward", app, namespace)?,
            forward_query_string(query)
        );
        self.get_typed_json(&path).await
    }

    /// Open one tunnelled connection to an instance's port
    /// (`/v1/ws/port-forward/{app}/{namespace}`).
    pub async fn ws_port_forward(
        &self,
        app: &str,
        namespace: &str,
        query: &crate::bun::port_forward::ForwardQuery,
    ) -> Result<
        tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
        RelishError,
    > {
        self.ws_connect(&format!(
            "{}?{}",
            app_path("/v1/ws/port-forward", app, namespace)?,
            forward_query_string(query)
        ))
        .await
    }

    /// Request a stop. In cluster mode, success means accepted desired state;
    /// workers retire asynchronously and may still be unreachable.
    pub async fn stop(&self, app: &str, namespace: &str) -> Result<(), RelishError> {
        let url = format!("{}{}", self.base_url, app_path("/v1/stop", app, namespace)?);
        let response = self
            .lease_header(self.http()?.post(&url))
            .send()
            .await
            .map_err(classify_error)?;

        let status = response.status().as_u16();
        if !response.status().is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(RelishError::ApiError { status, body });
        }

        Ok(())
    }

    /// Request removal (`POST /v1/delete/{app}/{namespace}`). Cluster cleanup
    /// is asynchronous; success does not confirm that every instance stopped.
    pub async fn delete(&self, app: &str, namespace: &str) -> Result<(), RelishError> {
        self.delete_with_force(app, namespace, false).await
    }

    /// [`delete`](Self::delete), with `force` to delete an app that GitOps
    /// manages (#693); the next sync recreates it while git declares it.
    pub async fn delete_with_force(
        &self,
        app: &str,
        namespace: &str,
        force: bool,
    ) -> Result<(), RelishError> {
        let url = format!(
            "{}{}{}",
            self.base_url,
            app_path("/v1/delete", app, namespace)?,
            force_query(force)
        );
        let response = self
            .lease_header(self.http()?.post(&url))
            .send()
            .await
            .map_err(classify_error)?;

        let status = response.status().as_u16();
        if !response.status().is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(RelishError::ApiError { status, body });
        }

        Ok(())
    }

    /// Clear an app's owner (`POST /v1/release/{app}/{namespace}`, #1125),
    /// handing it back to `relish apply` and GitOps. Only the owner's token
    /// or an admin may.
    pub async fn release(&self, app: &str, namespace: &str) -> Result<(), RelishError> {
        let url = format!(
            "{}{}",
            self.base_url,
            app_path("/v1/release", app, namespace)?
        );
        let response = self
            .lease_header(self.http()?.post(&url))
            .send()
            .await
            .map_err(classify_error)?;
        let status = response.status().as_u16();
        if !response.status().is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(RelishError::ApiError { status, body });
        }
        Ok(())
    }

    /// Snapshot an app's managed volumes; returns the created
    /// snapshots' metadata.
    pub async fn snapshot_create(
        &self,
        app: &str,
        namespace: &str,
        volume: Option<&str>,
        name: Option<&str>,
    ) -> Result<serde_json::Value, RelishError> {
        let url = format!("{}{}", self.base_url, snapshots_path(app, namespace)?);
        let body = serde_json::json!({ "volume": volume, "name": name });
        let response = self
            .http()?
            .post(&url)
            .json(&body)
            .send()
            .await
            .map_err(classify_error)?;

        let status = response.status().as_u16();
        if !response.status().is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(RelishError::ApiError { status, body });
        }
        response.json().await.map_err(classify_error)
    }

    /// List an app's snapshots, newest first.
    pub async fn snapshot_list(
        &self,
        app: &str,
        namespace: &str,
    ) -> Result<serde_json::Value, RelishError> {
        let url = format!("{}{}", self.base_url, snapshots_path(app, namespace)?);
        let response = self
            .http()?
            .get(&url)
            .send()
            .await
            .map_err(classify_error)?;

        let status = response.status().as_u16();
        if !response.status().is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(RelishError::ApiError { status, body });
        }
        response.json().await.map_err(classify_error)
    }

    /// Restore a snapshot over its live volume. The app must be
    /// stopped first; a 409 means it isn't, or that several volumes
    /// share the name and `volume` must pick one.
    pub async fn snapshot_restore(
        &self,
        app: &str,
        namespace: &str,
        name: &str,
        volume: Option<&str>,
    ) -> Result<(), RelishError> {
        let url = format!(
            "{}{}/restore",
            self.base_url,
            snapshots_path(app, namespace)?
        );
        let response = self
            .http()?
            .post(&url)
            .json(&serde_json::json!({ "name": name, "volume": volume }))
            .send()
            .await
            .map_err(classify_error)?;

        let status = response.status().as_u16();
        if !response.status().is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(RelishError::ApiError { status, body });
        }
        Ok(())
    }

    /// Delete a snapshot. `volume` picks between volumes that share
    /// the name.
    pub async fn snapshot_delete(
        &self,
        app: &str,
        namespace: &str,
        name: &str,
        volume: Option<&str>,
    ) -> Result<(), RelishError> {
        let url = format!(
            "{}{}/{}",
            self.base_url,
            snapshots_path(app, namespace)?,
            path_segment(name)?
        );
        let mut request = self.http()?.delete(&url);
        if let Some(volume) = volume {
            request = request.query(&[("volume", volume)]);
        }
        let response = request.send().await.map_err(classify_error)?;

        let status = response.status().as_u16();
        if !response.status().is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(RelishError::ApiError { status, body });
        }
        Ok(())
    }

    /// This node's managed volumes (`GET /v1/volumes`, #2121). Through
    /// [`BunClient::via_node`], another node's.
    pub async fn volumes(&self) -> Result<crate::bun::volume_retirement::NodeVolumes, RelishError> {
        self.get_typed_json("/v1/volumes").await
    }

    /// Remove one managed volume no app claims: `app`'s volume `path` in
    /// `namespace`, on `node` (#2121). Whichever node this client reaches
    /// sends the request on to `node`.
    pub async fn volume_delete(
        &self,
        app: &str,
        namespace: &str,
        path: &str,
        node: &str,
    ) -> Result<crate::bun::volume_retirement::VolumeRemoval, RelishError> {
        let url = format!(
            "{}/v1/volumes/{}/{}",
            self.base_url,
            checked_name(NameKind::Namespace, namespace)?,
            checked_name(NameKind::App, app)?
        );
        let response = self
            .http()?
            .delete(&url)
            .query(&[("path", path), ("node", node)])
            .send()
            .await
            .map_err(classify_error)?;
        let status = response.status().as_u16();
        if !response.status().is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(RelishError::ApiError { status, body });
        }
        response
            .json()
            .await
            .map_err(|error| RelishError::ApiError {
                status: 0,
                body: format!("failed to parse response: {error}"),
            })
    }

    /// Get logs for an app.
    ///
    /// When `follow` is false, returns the (optionally tailed) log output
    /// as a string. When `follow` is true, streams log lines to stdout
    /// via SSE and returns `Ok(String::new())` when the stream ends.
    pub async fn logs(
        &self,
        app: &str,
        namespace: &str,
        options: &LogOptions,
    ) -> Result<String, RelishError> {
        if options.follow {
            // Follow mode uses the SSE endpoint, which fans out across the
            // cluster but does not filter server-side, so filters apply here.
            return self.logs_follow(app, namespace, options).await;
        }
        Ok(self.log_lines(app, namespace, options).await?.render())
    }

    /// The lines a log query finds, before rendering, so `relish logs -o
    /// json` can print each with its time, node, instance and stream. It
    /// never follows: `options.follow` is ignored.
    pub async fn log_lines(
        &self,
        app: &str,
        namespace: &str,
        options: &LogOptions,
    ) -> Result<LogLines, RelishError> {
        // Try the cross-node query endpoint first.
        // In cluster mode this fans out to all nodes running the app.
        // In single-node mode it queries the local LogStore.
        let url = format!(
            "{}{}",
            self.base_url,
            app_path("/v1/logs/query", app, namespace)?
        );

        let mut store_answered = false;
        if let Ok(response) = self
            .http()?
            .get(&url)
            .query(&options.query_params())
            .send()
            .await
            && response.status().is_success()
            && let Ok(result) = response
                .json::<crate::ketchup::types::LogQueryResult>()
                .await
        {
            store_answered = true;
            // Filters also apply client-side: json_field has no server-side
            // equivalent, and grep re-checking is harmless when the server
            // already filtered.
            let filter = options.line_filter();
            let shown: Vec<_> = result
                .entries
                .into_iter()
                .filter(|entry| filter.matches(&entry.line))
                .collect();

            // Name every node that contributed nothing, and why.
            for warning in &result.warnings {
                eprintln!("warning: {warning}");
            }

            // If we got entries, return them
            if !shown.is_empty() {
                return Ok(LogLines::Stored(shown));
            }
        }

        // The agent's own endpoint answers plain text with no instance, time
        // or stream on each line, so it can't honour these filters: an empty
        // answer is the answer. The store holds its unflushed buffer too, so
        // nothing inside a window is missed by not asking the capture (#1515).
        let selected_run = options.instance.as_deref().is_some_and(|id| {
            id.strip_prefix("run-")
                .is_some_and(|id| id.parse::<u64>().is_ok())
        });
        if options.start.is_some()
            || options.end.is_some()
            || options.stream.is_some()
            || (options.instance.is_some() && !selected_run)
        {
            return Ok(LogLines::Captured(Vec::new()));
        }

        // Fall back to the local agent endpoint (process logs that
        // haven't been ingested into the LogStore yet)
        match self.logs_local(app, namespace, options).await {
            // The store already answered for every node; this one just
            // holds no capture of the app (#1515).
            Err(RelishError::ApiError { status: 404, .. }) if store_answered => {
                Ok(LogLines::Captured(Vec::new()))
            }
            other => other.map(LogLines::Captured),
        }
    }

    /// Query local agent logs (process stdout/stderr).
    async fn logs_local(
        &self,
        app: &str,
        namespace: &str,
        options: &LogOptions,
    ) -> Result<Vec<String>, RelishError> {
        let url = format!("{}{}", self.base_url, app_path("/v1/logs", app, namespace)?);

        let response = self
            .http()?
            .get(&url)
            .query(&options.query_params())
            .send()
            .await
            .map_err(classify_error)?;

        let status = response.status().as_u16();
        if !response.status().is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(RelishError::ApiError { status, body });
        }

        let json: serde_json::Value = response.json().await.map_err(|e| RelishError::ApiError {
            status: 0,
            body: format!("failed to parse response: {e}"),
        })?;

        let logs = json["logs"].as_str().unwrap_or("");
        let filter = options.line_filter();
        Ok(logs
            .lines()
            .filter(|line| filter.matches(line))
            .map(str::to_string)
            .collect())
    }

    /// Follow logs via the SSE stream. On a cluster the node follows every
    /// node that runs the app and prefixes each line with `[node instance]`;
    /// a node dropping out arrives as a warning on stderr and the stream
    /// carries on.
    async fn logs_follow(
        &self,
        app: &str,
        namespace: &str,
        options: &LogOptions,
    ) -> Result<String, RelishError> {
        let url = format!("{}{}", self.base_url, app_path("/v1/logs", app, namespace)?);
        let mut params = options.query_params();
        params.push(("follow".to_string(), "true".to_string()));

        let response = self
            .start_stream(self.streaming_http()?.get(&url).query(&params))
            .await?;

        let status = response.status().as_u16();
        if !response.status().is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(RelishError::ApiError { status, body });
        }

        let filter = options.line_filter();
        let mut stream = self.stream_body(response, false);
        let mut decoder = crate::ketchup::sse::SseDecoder::default();
        while let Some(chunk) = stream.next().await {
            let bytes = chunk?;
            for event in decoder.push(&bytes) {
                print_followed_event(&event, &filter);
            }
        }
        if let Some(event) = decoder.finish() {
            print_followed_event(&event, &filter);
        }

        Ok(String::new())
    }

    /// Execute a command inside a running instance, once, without stdin or
    /// a terminal. A command that ran answers with its output and exit
    /// code, whatever the code.
    pub async fn exec(
        &self,
        app: &str,
        namespace: &str,
        command: &[String],
    ) -> Result<crate::grill::ExecOutput, RelishError> {
        self.exec_with_timeout(app, namespace, command, None).await
    }

    /// [`Self::exec`], asking the agent to give up after `timeout` (held to
    /// [`crate::bun::agent::MAX_EXEC_TIMEOUT`]). The agent then answers `504`
    /// naming the app, and this waits long enough to hear it (#2128).
    pub async fn exec_with_timeout(
        &self,
        app: &str,
        namespace: &str,
        command: &[String],
        timeout: Option<std::time::Duration>,
    ) -> Result<crate::grill::ExecOutput, RelishError> {
        self.exec_in(app, namespace, command, None, timeout).await
    }

    /// [`Self::exec_with_timeout`] in the instance called `instance`, or in
    /// any running one of the app's on this node when it's `None` (#2682).
    pub async fn exec_in(
        &self,
        app: &str,
        namespace: &str,
        command: &[String],
        instance: Option<&str>,
        timeout: Option<std::time::Duration>,
    ) -> Result<crate::grill::ExecOutput, RelishError> {
        let url = format!("{}{}", self.base_url, app_path("/v1/exec", app, namespace)?);
        let mut body = serde_json::json!({ "command": command });
        if let Some(instance) = instance {
            body["instance"] = instance.into();
        }
        if let Some(timeout) = timeout {
            body["timeout_seconds"] = timeout.as_secs().max(1).into();
        }
        // The ordinary request deadline would race the agent's own: wait
        // past it, so the caller hears the agent's named `504`.
        let response = self
            .http()?
            .post(&url)
            .timeout(crate::bun::agent::client_exec_wait(timeout))
            .json(&body)
            .send()
            .await
            .map_err(classify_error)?;

        let status = response.status().as_u16();
        if !response.status().is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(RelishError::ApiError { status, body });
        }

        response.json().await.map_err(|e| RelishError::ApiError {
            status: 0,
            body: format!("failed to parse exec response: {e}"),
        })
    }

    /// Permanently retire a node after explicit external workload fencing.
    pub async fn decommission_node(
        &self,
        request: &crate::cluster::retirement::DecommissionRequest,
    ) -> Result<crate::cluster::retirement::NodeRetirement, RelishError> {
        request.validate().map_err(|reason| RelishError::ApiError {
            status: 0,
            body: reason.into(),
        })?;
        let body = serde_json::to_string(request).map_err(|error| RelishError::ApiError {
            status: 0,
            body: error.to_string(),
        })?;
        let response = self.post_json("/v1/nodes/decommission", body).await?;
        let retirement: crate::cluster::retirement::NodeRetirement =
            serde_json::from_value(response).map_err(|error| RelishError::ApiError {
                status: 0,
                body: format!("invalid decommission response: {error}"),
            })?;
        if retirement.node_id != request.node_id
            || retirement.retired_by.is_empty()
            || retirement.retired_at_unix_ms == 0
        {
            return Err(RelishError::ApiError {
                status: 0,
                body: "decommission response does not confirm this identity".into(),
            });
        }
        Ok(retirement)
    }

    /// Cordon `node` for the operator (`POST /v1/nodes/{node}/cordon`,
    /// #656): it takes no new work.
    pub async fn cordon_node(
        &self,
        node: &str,
    ) -> Result<crate::relish::drain_cmd::CordonAnswer, RelishError> {
        let response = self
            .post_json(&format!("/v1/nodes/{node}/cordon"), String::new())
            .await?;
        serde_json::from_value(response).map_err(|error| RelishError::ApiError {
            status: 0,
            body: format!("invalid cordon response: {error}"),
        })
    }

    /// End `node`'s drain and clear the operator's cordon
    /// (`POST /v1/nodes/{node}/uncordon`).
    pub async fn uncordon_node(
        &self,
        node: &str,
    ) -> Result<crate::relish::drain_cmd::CordonAnswer, RelishError> {
        let response = self
            .post_json(&format!("/v1/nodes/{node}/uncordon"), String::new())
            .await?;
        serde_json::from_value(response).map_err(|error| RelishError::ApiError {
            status: 0,
            body: format!("invalid uncordon response: {error}"),
        })
    }

    /// Start draining `node` (`POST /v1/nodes/{node}/drain`).
    pub async fn drain_node(
        &self,
        node: &str,
        request: &crate::bun::api::DrainRequest,
    ) -> Result<crate::cluster::drain::DrainStatus, RelishError> {
        let body = serde_json::to_string(request).map_err(RelishError::SerialiseJson)?;
        let response = self
            .post_json(&format!("/v1/nodes/{node}/drain"), body)
            .await?;
        serde_json::from_value(response).map_err(|error| RelishError::ApiError {
            status: 0,
            body: format!("invalid drain response: {error}"),
        })
    }

    /// Where `node`'s drain stands (`GET /v1/nodes/{node}/drain`).
    pub async fn drain_status(
        &self,
        node: &str,
    ) -> Result<crate::cluster::drain::DrainStatus, RelishError> {
        self.get_typed_json(&format!("/v1/nodes/{node}/drain"))
            .await
    }

    /// The whole cluster at a glance (`GET /v1/cluster/summary`).
    pub async fn cluster_summary(
        &self,
    ) -> Result<crate::bun::summary::ClusterSummary, RelishError> {
        self.get_typed_json("/v1/cluster/summary").await
    }

    /// [`Self::cluster_summary`] with the apps confined to `namespace`
    /// (`relish status -n`, #2878).
    pub async fn cluster_summary_in(
        &self,
        namespace: Option<&str>,
    ) -> Result<crate::bun::summary::ClusterSummary, RelishError> {
        match namespace {
            None => self.cluster_summary().await,
            Some(namespace) => {
                let mut query = url::form_urlencoded::Serializer::new(String::new());
                query.append_pair("namespace", namespace);
                self.get_typed_json(&format!("/v1/cluster/summary?{}", query.finish()))
                    .await
            }
        }
    }

    /// This node's own share of the summary: its version, usage and disks
    /// (`GET /v1/cluster/summary/node`). Pair it with [`Self::via_node`] to
    /// ask one node.
    pub async fn node_summary(&self) -> Result<crate::bun::summary::NodeSummary, RelishError> {
        self.get_typed_json("/v1/cluster/summary/node").await
    }

    /// What the scheduler has committed on each node
    /// (`GET /v1/cluster/capacity`).
    pub async fn cluster_capacity(
        &self,
    ) -> Result<crate::bun::summary::ClusterCapacity, RelishError> {
        self.get_typed_json("/v1/cluster/capacity").await
    }

    /// Get cluster node membership.
    pub async fn nodes(&self) -> Result<Vec<NodeStatus>, RelishError> {
        let url = format!("{}/v1/cluster/nodes", self.base_url);
        let response = self
            .http()?
            .get(&url)
            .send()
            .await
            .map_err(classify_error)?;

        let status = response.status().as_u16();
        if !response.status().is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(RelishError::ApiError { status, body });
        }

        let nodes: Vec<NodeStatus> = response.json().await.map_err(|e| RelishError::ApiError {
            status: 0,
            body: format!("failed to parse response: {e}"),
        })?;

        Ok(nodes)
    }

    /// Get council (Raft) status.
    pub async fn council(&self) -> Result<CouncilStatus, RelishError> {
        let url = format!("{}/v1/cluster/council", self.base_url);
        let response = self
            .http()?
            .get(&url)
            .send()
            .await
            .map_err(classify_error)?;

        let status = response.status().as_u16();
        if !response.status().is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(RelishError::ApiError { status, body });
        }

        let council: CouncilStatus = response.json().await.map_err(|e| RelishError::ApiError {
            status: 0,
            body: format!("failed to parse response: {e}"),
        })?;

        Ok(council)
    }

    /// Inject a fault (Smoker API).
    pub async fn inject_fault(
        &self,
        request: &crate::smoker::types::FaultRequest,
    ) -> Result<crate::smoker::types::FaultSummary, RelishError> {
        let url = format!("{}/v1/fault", self.base_url);
        let response = self
            .http()?
            .post(&url)
            .json(request)
            .send()
            .await
            .map_err(classify_error)?;

        let status = response.status().as_u16();
        if !response.status().is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(RelishError::ApiError { status, body });
        }

        response.json().await.map_err(|e| RelishError::ApiError {
            status: 0,
            body: format!("failed to parse response: {e}"),
        })
    }

    /// Clear one fault by id, on `node` when given.
    ///
    /// Reversing a node fault is immediate, but the owning node then waits a
    /// few seconds for the leader to release the fault's cluster reservation
    /// and answers 504 "retry the clear" if it hasn't yet. A clear is
    /// idempotent (the node keeps the reservation until it is released), so
    /// this asks again for up to [`FAULT_CLEAR_RETRY_BUDGET`] before handing
    /// the 504 back.
    pub async fn clear_fault(
        &self,
        id: u64,
        node: Option<&str>,
        acknowledged: bool,
    ) -> Result<String, RelishError> {
        self.clear_fault_within(id, node, acknowledged, FAULT_CLEAR_RETRY_BUDGET)
            .await
    }

    /// [`Self::clear_fault`], retrying a 504 for at most `budget`.
    pub(crate) async fn clear_fault_within(
        &self,
        id: u64,
        node: Option<&str>,
        acknowledged: bool,
        budget: std::time::Duration,
    ) -> Result<String, RelishError> {
        let deadline = tokio::time::Instant::now() + budget;
        loop {
            match self.clear_fault_once(id, node, acknowledged).await {
                Err(RelishError::ApiError { status: 504, .. })
                    if tokio::time::Instant::now() + FAULT_CLEAR_RETRY_PAUSE < deadline =>
                {
                    tokio::time::sleep(FAULT_CLEAR_RETRY_PAUSE).await;
                }
                result => return result,
            }
        }
    }

    async fn clear_fault_once(
        &self,
        id: u64,
        node: Option<&str>,
        acknowledged: bool,
    ) -> Result<String, RelishError> {
        let url = format!("{}/v1/fault/{id}", self.base_url);
        let mut request = self.http()?.delete(&url);
        if let Some(node) = node {
            request = request.query(&[
                ("node", node),
                ("acknowledged", if acknowledged { "true" } else { "false" }),
            ]);
        }
        let response = request.send().await.map_err(classify_error)?;

        let status = response.status().as_u16();
        if !response.status().is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(RelishError::ApiError { status, body });
        }

        let json: serde_json::Value = response.json().await.map_err(|e| RelishError::ApiError {
            status: 0,
            body: format!("failed to parse response: {e}"),
        })?;
        Ok(json["message"].as_str().unwrap_or("ok").to_string())
    }

    /// Clear every active fault the token may clear: every workload fault
    /// for an unscoped token, only those in its scope for a scoped one
    /// (#2844). `namespace` confines the clear to one namespace, `node` to
    /// one node (#2877).
    pub async fn clear_all_faults(
        &self,
        namespace: Option<&str>,
        node: Option<&str>,
    ) -> Result<String, RelishError> {
        self.clear_faults_where(None, namespace, node).await
    }

    /// Clear every active fault targeting `service`.
    pub async fn clear_faults_by_service(
        &self,
        service: &str,
        namespace: Option<&str>,
    ) -> Result<String, RelishError> {
        self.clear_faults_where(Some(service), namespace, None)
            .await
    }

    /// `DELETE /v1/fault` with whichever of `service`, `namespace` and
    /// `node` are given, answering the cluster's description of what it
    /// cleared.
    pub async fn clear_faults_where(
        &self,
        service: Option<&str>,
        namespace: Option<&str>,
        node: Option<&str>,
    ) -> Result<String, RelishError> {
        let query: Vec<(&str, &str)> = [
            ("service", service),
            ("namespace", namespace),
            ("node", node),
        ]
        .into_iter()
        .filter_map(|(key, value)| Some((key, value?)))
        .collect();
        let url = format!("{}/v1/fault", self.base_url);
        let response = self
            .http()?
            .delete(&url)
            .query(&query)
            .send()
            .await
            .map_err(classify_error)?;

        let status = response.status().as_u16();
        if !response.status().is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(RelishError::ApiError { status, body });
        }

        let json: serde_json::Value = response.json().await.map_err(|e| RelishError::ApiError {
            status: 0,
            body: format!("failed to parse response: {e}"),
        })?;
        Ok(json["message"].as_str().unwrap_or("ok").to_string())
    }

    /// List all active faults.
    pub async fn list_faults(
        &self,
    ) -> Result<Vec<crate::smoker::types::FaultSummary>, RelishError> {
        let url = format!("{}/v1/fault", self.base_url);
        let response = self
            .http()?
            .get(&url)
            .send()
            .await
            .map_err(classify_error)?;

        let status = response.status().as_u16();
        if !response.status().is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(RelishError::ApiError { status, body });
        }

        response.json().await.map_err(|e| RelishError::ApiError {
            status: 0,
            body: format!("failed to parse response: {e}"),
        })
    }

    /// The answering node's own workloads with their latest CPU and memory
    /// samples (`GET /v1/top`), for the appliance console's Workloads tab.
    pub async fn node_top(&self) -> Result<Vec<crate::bun::top::TopRow>, RelishError> {
        self.get_typed_json("/v1/top").await
    }

    /// Every node's workloads with their latest CPU and memory samples.
    pub async fn cluster_top(&self) -> Result<crate::bun::top::ClusterTop, RelishError> {
        self.get_typed_json("/v1/top?cluster=true").await
    }

    /// List every node's active faults, each tagged with its node.
    pub async fn list_cluster_faults(
        &self,
    ) -> Result<crate::bun::api::ClusterFaultList, RelishError> {
        self.get_typed_json("/v1/fault?cluster=true").await
    }

    /// Resolve a service name to its VIP and backends.
    pub async fn resolve(
        &self,
        name: &str,
    ) -> Result<crate::onion::types::ResolveResponse, RelishError> {
        let url = format!("{}/v1/resolve/{}", self.base_url, path_segment(name)?);
        let response = self
            .http()?
            .get(&url)
            .send()
            .await
            .map_err(classify_error)?;

        let status = response.status().as_u16();
        if !response.status().is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(RelishError::ApiError { status, body });
        }

        response.json().await.map_err(|e| RelishError::ApiError {
            status: 0,
            body: format!("failed to parse resolve response: {e}"),
        })
    }

    /// List all registered services.
    pub async fn resolve_all(
        &self,
    ) -> Result<Vec<crate::onion::types::ResolveResponse>, RelishError> {
        let url = format!("{}/v1/resolve", self.base_url);
        let response = self
            .http()?
            .get(&url)
            .send()
            .await
            .map_err(classify_error)?;

        let status = response.status().as_u16();
        if !response.status().is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(RelishError::ApiError { status, body });
        }

        response.json().await.map_err(|e| RelishError::ApiError {
            status: 0,
            body: format!("failed to parse resolve response: {e}"),
        })
    }

    /// List all ingress routes.
    pub async fn routes(&self) -> Result<Vec<crate::wrapper::types::RouteInfo>, RelishError> {
        let url = format!("{}/v1/routes", self.base_url);
        let response = self
            .http()?
            .get(&url)
            .send()
            .await
            .map_err(classify_error)?;

        let status = response.status().as_u16();
        if !response.status().is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(RelishError::ApiError { status, body });
        }

        response.json().await.map_err(|e| RelishError::ApiError {
            status: 0,
            body: format!("failed to parse routes response: {e}"),
        })
    }

    /// Delete `repository:tag` through the registry at `registry`
    /// (`DELETE /v2/<repository>/manifests/<tag>`), with this client's
    /// token and cluster-CA trust.
    pub async fn delete_image_tag(
        &self,
        registry: &str,
        repository: &str,
        tag: &str,
    ) -> Result<(), RelishError> {
        let http = self
            .registry_http_client(registry)
            .map_err(|body| RelishError::ApiError { status: 0, body })?;
        let url = format!(
            "{}/v2/{repository}/manifests/{tag}",
            registry.trim_end_matches('/')
        );
        let response = http.delete(&url).send().await.map_err(classify_error)?;
        let status = response.status().as_u16();
        if !response.status().is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(RelishError::ApiError { status, body });
        }
        Ok(())
    }

    /// List images in the local Pickle registry.
    pub async fn images(&self) -> Result<serde_json::Value, RelishError> {
        let url = format!("{}/v1/images", self.base_url);
        let response = self
            .http()?
            .get(&url)
            .send()
            .await
            .map_err(classify_error)?;

        let status = response.status().as_u16();
        if !response.status().is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(RelishError::ApiError { status, body });
        }

        response.json().await.map_err(|e| RelishError::ApiError {
            status: 0,
            body: format!("failed to parse images response: {e}"),
        })
    }

    /// Submit a build job to the agent.
    ///
    /// The registry destination is server-owned (JOB2): the node uses
    /// its own `[images] registry_port`, so the CLI does not (and must
    /// not) send one in the body.
    pub async fn submit_build(
        &self,
        name: &str,
        context_digest: &str,
        spec: &crate::config::build::BuildSpec,
    ) -> Result<u64, RelishError> {
        let url = format!("{}/v1/build", self.base_url);
        let response = self
            .http()?
            .post(&url)
            .json(&serde_json::json!({
                "name": name,
                "context_digest": context_digest,
                "spec": spec,
            }))
            .send()
            .await
            .map_err(classify_error)?;

        let status = response.status().as_u16();
        if !response.status().is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(RelishError::ApiError { status, body });
        }

        let json: serde_json::Value = response.json().await.map_err(|e| RelishError::ApiError {
            status: 0,
            body: format!("failed to parse response: {e}"),
        })?;
        json["build_id"]
            .as_u64()
            .ok_or_else(|| RelishError::ApiError {
                status,
                body: format!("no build_id in response: {json}"),
            })
    }

    /// Progress of a submitted build (`GET /v1/build/{id}`).
    pub async fn build_status(&self, build_id: u64) -> Result<serde_json::Value, RelishError> {
        let url = format!("{}/v1/build/{build_id}", self.base_url);
        let response = self
            .http()?
            .get(&url)
            .send()
            .await
            .map_err(classify_error)?;

        let status = response.status().as_u16();
        if !response.status().is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(RelishError::ApiError { status, body });
        }
        response.json().await.map_err(classify_error)
    }

    /// List API tokens: names, roles, scopes, times and last use; never a
    /// secret.
    pub async fn token_list(&self) -> Result<TokenListing, RelishError> {
        self.get_typed_json::<TokenListing>("/v1/token/list").await
    }

    /// Ask the cluster whether this client's token is an admin one.
    ///
    /// There's no "who am I" route, so this asks for `GET /v1/token/list`,
    /// which only admin may read and which changes nothing: 2xx is admin,
    /// 403 a valid token with a lesser role, 401 a token the cluster
    /// rejects. Any other answer is an error. The caller bounds the wait.
    pub async fn token_access(&self) -> Result<TokenAccess, RelishError> {
        let response = self
            .http()?
            .get(format!("{}/v1/token/list", self.base_url))
            .send()
            .await
            .map_err(classify_error)?;
        let status = response.status();
        if status.is_success() {
            return Ok(TokenAccess::Admin);
        }
        match status.as_u16() {
            401 => Ok(TokenAccess::Rejected),
            403 => Ok(TokenAccess::Lesser),
            code => Err(RelishError::ApiError {
                status: code,
                body: response.text().await.unwrap_or_default(),
            }),
        }
    }

    /// Create an API token via the agent (persisted in Raft). Returns the
    /// plaintext, shown once, and when it expires.
    pub async fn token_create(&self, request: &TokenRequest) -> Result<IssuedToken, RelishError> {
        let (ttl_days, ttl_seconds, no_expiry) = match request.lifetime {
            TokenLifetime::Default => (None, None, false),
            TokenLifetime::Days(days) => (Some(days), None, false),
            TokenLifetime::Never => (None, None, true),
            TokenLifetime::Seconds(seconds) => (None, Some(seconds), false),
        };
        self.issue_token(
            "/v1/token/create",
            serde_json::json!({
                "name": request.name, "role": request.role, "apps": request.apps,
                "namespaces": request.namespaces, "ttl_days": ttl_days,
                "ttl_seconds": ttl_seconds, "agent": request.agent,
                "faults": request.faults, "no_expiry": no_expiry, "inherit_permissions": request.inherit_permissions,
            }),
        )
        .await
    }

    /// Mint a namespace-scoped Deployer token whose lifetime and cleanup belong to a test lease.
    pub async fn token_create_with_lease(
        &self,
        name: &str,
        namespace: &str,
        lease_id: &str,
    ) -> Result<String, RelishError> {
        let issued = self
            .issue_token(
                "/v1/token/create",
                serde_json::json!({
                    "name": name, "role": "deployer", "namespaces": [namespace], "lease_id": lease_id,
                }),
            )
            .await?;
        Ok(issued.token)
    }

    /// Give an API token a new secret (`POST /v1/token/rotate`). The old
    /// secret keeps working for `grace_hours` (the server's 24 unless
    /// given; 0 ends it at once).
    pub async fn token_rotate(
        &self,
        name: &str,
        grace_hours: Option<u64>,
    ) -> Result<IssuedToken, RelishError> {
        self.issue_token(
            "/v1/token/rotate",
            serde_json::json!({ "name": name, "grace_hours": grace_hours }),
        )
        .await
    }

    /// POST `body` to a route that answers with a freshly issued secret.
    async fn issue_token(
        &self,
        path: &str,
        body: serde_json::Value,
    ) -> Result<IssuedToken, RelishError> {
        let url = format!("{}{path}", self.base_url);
        let response = self
            .http()?
            .post(&url)
            .json(&body)
            .send()
            .await
            .map_err(classify_error)?;

        let status = response.status().as_u16();
        if !response.status().is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(RelishError::ApiError {
                status,
                body: api_sentence(body),
            });
        }

        response
            .json::<IssuedToken>()
            .await
            .map_err(|e| RelishError::ApiError {
                status: 0,
                body: format!("failed to parse response: {e}"),
            })
    }

    /// Revoke an API token by name.
    pub async fn token_revoke(&self, name: &str) -> Result<String, RelishError> {
        let url = format!("{}/v1/token/revoke", self.base_url);
        let response = self
            .http()?
            .post(&url)
            .json(&serde_json::json!({ "name": name }))
            .send()
            .await
            .map_err(classify_error)?;

        let status = response.status().as_u16();
        if !response.status().is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(RelishError::ApiError { status, body });
        }

        let json: serde_json::Value = response.json().await.map_err(|e| RelishError::ApiError {
            status: 0,
            body: format!("failed to parse response: {e}"),
        })?;
        Ok(json["message"]
            .as_str()
            .unwrap_or("token revoked")
            .to_string())
    }

    /// The join tokens the council holds, without the tokens themselves.
    pub async fn join_token_list(
        &self,
    ) -> Result<Vec<crate::sesame::join::JoinTokenSummary>, RelishError> {
        let url = format!("{}/v1/join-token/list", self.base_url);
        let response = self
            .http()?
            .get(&url)
            .send()
            .await
            .map_err(classify_error)?;
        let status = response.status().as_u16();
        if !response.status().is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(RelishError::ApiError { status, body });
        }
        #[derive(serde::Deserialize)]
        struct Listing {
            join_tokens: Vec<crate::sesame::join::JoinTokenSummary>,
        }
        let listing: Listing = response.json().await.map_err(|e| RelishError::ApiError {
            status: 0,
            body: format!("failed to parse join-token list: {e}"),
        })?;
        Ok(listing.join_tokens)
    }

    /// Revoke a node id's unused join tokens; returns how many.
    pub async fn join_token_revoke(&self, node_id: &str) -> Result<u64, RelishError> {
        let url = format!("{}/v1/join-token/revoke", self.base_url);
        let response = self
            .http()?
            .post(&url)
            .json(&serde_json::json!({ "node_id": node_id }))
            .send()
            .await
            .map_err(classify_error)?;
        let status = response.status().as_u16();
        if !response.status().is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(RelishError::ApiError { status, body });
        }
        let json: serde_json::Value = response.json().await.map_err(|e| RelishError::ApiError {
            status: 0,
            body: format!("failed to parse join-token revoke response: {e}"),
        })?;
        Ok(json["revoked"].as_u64().unwrap_or(0))
    }

    /// Open a join window (G2) on this node: let `address` through its
    /// perimeter firewall for `minutes` (at most 60).
    pub async fn perimeter_admit(
        &self,
        address: std::net::IpAddr,
        minutes: u64,
    ) -> Result<(), RelishError> {
        let url = format!("{}/v1/perimeter/admit", self.base_url);
        let response = self
            .http()?
            .post(&url)
            .json(&serde_json::json!({ "address": address, "minutes": minutes }))
            .send()
            .await
            .map_err(classify_error)?;
        if !response.status().is_success() {
            let status = response.status().as_u16();
            let body = response.text().await.unwrap_or_default();
            return Err(RelishError::ApiError { status, body });
        }
        Ok(())
    }

    /// Create a single-use node join token. The server commits only its hash
    /// to Raft and returns the plaintext once.
    pub async fn join_token_create(
        &self,
        node_id: &str,
        ttl_seconds: u64,
    ) -> Result<String, RelishError> {
        self.join_token_create_with(node_id, ttl_seconds, false)
            .await
    }

    /// A join token for a seed: like [`Self::join_token_create`], but it
    /// may last up to a week.
    pub async fn join_token_create_for_seed(
        &self,
        node_id: &str,
        ttl_seconds: u64,
    ) -> Result<String, RelishError> {
        self.join_token_create_with(node_id, ttl_seconds, true)
            .await
    }

    async fn join_token_create_with(
        &self,
        node_id: &str,
        ttl_seconds: u64,
        seed: bool,
    ) -> Result<String, RelishError> {
        let url = format!("{}/v1/join-token/create", self.base_url);
        let response = self
            .http()?
            .post(&url)
            .json(&serde_json::json!({ "ttl_seconds": ttl_seconds, "node_id": node_id, "seed": seed }))
            .send()
            .await
            .map_err(classify_error)?;

        let status = response.status().as_u16();
        if !response.status().is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(RelishError::ApiError { status, body });
        }

        let json: serde_json::Value = response.json().await.map_err(|e| RelishError::ApiError {
            status: 0,
            body: format!("failed to parse join-token response: {e}"),
        })?;
        json["token"]
            .as_str()
            .map(str::to_string)
            .ok_or_else(|| RelishError::ApiError {
                status: 0,
                body: "response missing join token".to_string(),
            })
    }

    /// Fetch the active public recipient without accessing cluster key files:
    /// the cluster's, or `namespace`'s own key (F05 I4).
    pub async fn secret_public_key(
        &self,
        namespace: Option<&str>,
    ) -> Result<crate::sesame::types::SecretPublicKey, RelishError> {
        self.get_typed_json(&secret_public_key_path(namespace))
            .await
    }

    /// Read the cluster's configuration for `relish cluster export`
    /// (`POST /v1/cluster/export`, #2108): secrets sealed to `seal_to`, or
    /// left out without it. It changes nothing on the cluster.
    pub async fn cluster_export(
        &self,
        seal_to: Option<&str>,
    ) -> Result<crate::bun::cluster_export::ClusterExport, RelishError> {
        let request = crate::bun::cluster_export::ExportRequest {
            seal_to: seal_to.map(str::to_string),
        };
        let body = serde_json::to_string(&request).map_err(RelishError::SerialiseJson)?;
        let answer = self.post_json("/v1/cluster/export", body).await?;
        serde_json::from_value(answer).map_err(|error| RelishError::ApiError {
            status: 0,
            body: format!("failed to parse the export: {error}"),
        })
    }

    /// Rotate or finalise a secret encryption key: the cluster's, or
    /// `namespace`'s own.
    pub async fn secret_rotate(
        &self,
        finalize: bool,
        namespace: Option<&str>,
    ) -> Result<String, RelishError> {
        let url = format!("{}/v1/secret/rotate", self.base_url);
        let mut body = serde_json::json!({ "finalize": finalize });
        if let Some(namespace) = namespace {
            body["namespace"] = serde_json::Value::from(namespace);
        }
        let response = self
            .http()?
            .post(&url)
            .json(&body)
            .send()
            .await
            .map_err(classify_error)?;

        let status = response.status().as_u16();
        if !response.status().is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(RelishError::ApiError { status, body });
        }

        let json: serde_json::Value = response.json().await.map_err(|e| RelishError::ApiError {
            status: 0,
            body: format!("failed to parse response: {e}"),
        })?;
        Ok(json["message"]
            .as_str()
            .unwrap_or("rotation complete")
            .to_string())
    }

    /// Submit a locally made image signature for the cluster to attach.
    pub async fn sign_image(
        &self,
        submission: &crate::pickle::signing::SignatureSubmission,
    ) -> Result<String, RelishError> {
        let url = format!("{}/v1/identity/sign", self.base_url);
        let response = self
            .http()?
            .post(&url)
            .json(submission)
            .send()
            .await
            .map_err(classify_error)?;

        let status = response.status().as_u16();
        if !response.status().is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(RelishError::ApiError { status, body });
        }

        let json: serde_json::Value = response.json().await.map_err(|e| RelishError::ApiError {
            status: 0,
            body: format!("failed to parse response: {e}"),
        })?;
        Ok(json["message"]
            .as_str()
            .unwrap_or("signature attached")
            .to_string())
    }

    /// Submit a batch of jobs for high-throughput scheduling.
    /// Submit a batch: full job specs travel with the request, so the
    /// cluster needs no prior deploy of them. Returns the response
    /// JSON (`batch_id`, `assigned`, `unschedulable`).
    ///
    /// `idempotency_key`, when given, travels as the `Idempotency-Key` header: a retry
    /// with the same key and jobs returns the first attempt's runs.
    pub async fn submit_batch(
        &self,
        jobs: &std::collections::BTreeMap<String, crate::config::job::JobSpec>,
        idempotency_key: Option<&str>,
    ) -> Result<serde_json::Value, RelishError> {
        let url = format!("{}/v1/batch", self.base_url);
        let payload = serde_json::json!({
            "jobs": jobs
                .iter()
                .map(|(name, spec)| {
                    serde_json::json!({ "name": name, "spec": spec })
                })
                .collect::<Vec<_>>(),
        });
        let request = self.http()?.post(&url).json(&payload);
        let response = with_idempotency_key(request, idempotency_key)
            .send()
            .await
            .map_err(classify_error)?;

        let status = response.status().as_u16();
        if !response.status().is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(RelishError::ApiError { status, body });
        }

        response.json().await.map_err(|e| RelishError::ApiError {
            status: 0,
            body: format!("failed to parse response: {e}"),
        })
    }

    /// Bounded common run summaries or reusable schedule definitions.
    pub async fn job_summaries(&self, definitions: bool) -> Result<serde_json::Value, RelishError> {
        self.get_json(if definitions {
            "/v1/jobs/definitions"
        } else {
            "/v1/batch/summaries"
        })
        .await
    }
    /// An operator decision bound to the exact unknown owner generations.
    pub async fn replay_job(
        &self,
        id: u64,
        node: &str,
        digest: &str,
    ) -> Result<serde_json::Value, RelishError> {
        let response = self
            .http()?
            .post(format!("{}/v1/jobs/runs/{id}/replay", self.base_url))
            .json(&serde_json::json!({"node":node,"grant_digest":digest,"acknowledged":true}))
            .send()
            .await
            .map_err(classify_error)?;
        json_or_api_error(response).await
    }

    /// Submit a task array (`POST /v1/batch/array`). `idempotency_key`,
    /// when given, travels as the `Idempotency-Key` header, so a retry after an
    /// uncertain timeout returns the same run rather than a second array.
    pub async fn submit_task_array(
        &self,
        request: &crate::bun::task_array_api::TaskArraySubmitRequest,
        idempotency_key: Option<&str>,
    ) -> Result<serde_json::Value, RelishError> {
        let url = format!("{}/v1/batch/array", self.base_url);
        let builder = self.http()?.post(&url).json(request);
        let response = with_idempotency_key(builder, idempotency_key)
            .send()
            .await
            .map_err(classify_error)?;
        json_or_api_error(response).await
    }

    /// Admit all manifest profiles through one durable request. A retry with
    /// the same `idempotency_key` and manifest returns the existing runs;
    /// without one, the cluster treats every request as new work.
    pub async fn submit_task_manifest(
        &self,
        request: &crate::bun::task_array_api::TaskManifestRequest,
        idempotency_key: Option<&str>,
    ) -> Result<serde_json::Value, RelishError> {
        let builder = self
            .http()?
            .post(format!("{}/v1/batch/manifest", self.base_url))
            .json(request);
        let response = with_idempotency_key(builder, idempotency_key)
            .send()
            .await
            .map_err(classify_error)?;
        json_or_api_error(response).await
    }

    /// Cancel a task array (`POST /v1/batch/{id}/cancel`).
    pub async fn cancel_batch(&self, batch_id: u64) -> Result<(), RelishError> {
        let url = format!("{}/v1/batch/{batch_id}/cancel", self.base_url);
        let response = self
            .http()?
            .post(&url)
            .send()
            .await
            .map_err(classify_error)?;
        let status = response.status().as_u16();
        if !response.status().is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(RelishError::ApiError { status, body });
        }
        Ok(())
    }

    /// Per-task outcomes of a task array (`GET /v1/batch/{id}/results`).
    pub async fn batch_results(
        &self,
        batch_id: u64,
        failed_only: bool,
        limit: usize,
    ) -> Result<crate::bun::task_array_api::TaskResults, RelishError> {
        self.batch_results_page(batch_id, failed_only, limit, None, None)
            .await
    }

    /// Read a bounded cursor page, or address one stable task index.
    pub async fn batch_results_page(
        &self,
        batch_id: u64,
        failed_only: bool,
        limit: usize,
        after: Option<u32>,
        index: Option<u32>,
    ) -> Result<crate::bun::task_array_api::TaskResults, RelishError> {
        let url = format!(
            "{}/v1/batch/{batch_id}/results?failed={failed_only}&limit={limit}{}{}",
            self.base_url,
            after.map_or(String::new(), |a| format!("&after={a}")),
            index.map_or(String::new(), |i| format!("&index={i}"))
        );
        let response = self
            .http()?
            .get(&url)
            .send()
            .await
            .map_err(classify_error)?;
        json_or_api_error(response).await
    }

    /// A failed task's kept output (`GET /v1/batch/{id}/tasks/{index}/logs`).
    pub async fn task_logs(&self, batch_id: u64, index: u32) -> Result<Vec<u8>, RelishError> {
        let url = format!("{}/v1/batch/{batch_id}/tasks/{index}/logs", self.base_url);
        let response = self
            .http()?
            .get(&url)
            .send()
            .await
            .map_err(classify_error)?;
        let status = response.status().as_u16();
        if !response.status().is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(RelishError::ApiError { status, body });
        }
        Ok(response.bytes().await.map_err(classify_error)?.to_vec())
    }

    /// Progress of a submitted batch (`GET /v1/batch/{id}`).
    pub async fn batch_status(&self, batch_id: u64) -> Result<serde_json::Value, RelishError> {
        let url = format!("{}/v1/batch/{batch_id}", self.base_url);
        let response = self
            .http()?
            .get(&url)
            .send()
            .await
            .map_err(classify_error)?;

        let status = response.status().as_u16();
        if !response.status().is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(RelishError::ApiError { status, body });
        }
        response.json().await.map_err(classify_error)
    }

    // ---- self-upgrade (Phase 14) ----

    /// The version the node reports (`GET /v1/version`).
    pub async fn node_version(&self) -> Result<String, RelishError> {
        let json = self.get_json("/v1/version").await?;
        Ok(json["version"].as_str().unwrap_or("?").to_string())
    }

    /// Node-level upgrade status.
    pub async fn upgrade_status(&self) -> Result<serde_json::Value, RelishError> {
        self.get_json("/v1/upgrade/status").await
    }

    /// Cluster-level upgrade state (errors when there is no council).
    pub async fn upgrade_cluster(&self) -> Result<serde_json::Value, RelishError> {
        self.get_json("/v1/upgrade/cluster").await
    }

    /// Apply a node-level upgrade directive. The response's `status` is
    /// `upgrading`, or `already_running` when the node runs exactly this
    /// binary already.
    pub async fn upgrade_apply(
        &self,
        directive: &crate::upgrade::types::UpgradeDirective,
    ) -> Result<serde_json::Value, RelishError> {
        let body = serde_json::to_string(directive).map_err(RelishError::SerialiseJson)?;
        self.post_json("/v1/upgrade/apply", body).await
    }

    /// Start a cluster-wide rolling upgrade (leader only).
    pub async fn upgrade_start(
        &self,
        request: &serde_json::Value,
    ) -> Result<serde_json::Value, RelishError> {
        self.post_json("/v1/upgrade/start", request.to_string())
            .await
    }

    /// Start a cluster-wide rolling rollback (leader only).
    pub async fn upgrade_cluster_rollback(
        &self,
        request: &serde_json::Value,
    ) -> Result<serde_json::Value, RelishError> {
        self.post_json("/v1/upgrade/cluster-rollback", request.to_string())
            .await
    }

    /// Roll this node back to a previous binary version.
    pub async fn upgrade_node_rollback(&self, version: Option<&str>) -> Result<(), RelishError> {
        let body = match version {
            Some(version) => serde_json::json!({ "version": version }).to_string(),
            None => String::new(),
        };
        self.post_json("/v1/upgrade/rollback", body)
            .await
            .map(|_| ())
    }

    /// Un-pause a paused cluster upgrade (leader only).
    pub async fn upgrade_resume(&self) -> Result<(), RelishError> {
        self.post_json("/v1/upgrade/resume", String::new())
            .await
            .map(|_| ())
    }

    /// End a paused cluster upgrade in which no node moved (leader only).
    /// Returns the aborted run's id.
    pub async fn upgrade_abort(&self) -> Result<String, RelishError> {
        let response = self.post_json("/v1/upgrade/abort", String::new()).await?;
        Ok(response["upgrade_id"].as_str().unwrap_or("?").to_string())
    }

    /// This node's `/v1/version`, as JSON (it carries the appliance OS
    /// fields `os_version` and `os_update`).
    pub async fn version_json(&self) -> Result<serde_json::Value, RelishError> {
        self.get_json("/v1/version").await
    }

    /// The OS rollout in progress and the finished ones.
    pub async fn os_rollout(&self) -> Result<serde_json::Value, RelishError> {
        self.get_json("/v1/os/rollout").await
    }

    /// The OS rollout in progress and the finished ones, with their steps
    /// (#3212).
    pub async fn os_rollouts(&self) -> Result<crate::os::rollout::OsRollouts, RelishError> {
        self.get_typed_json("/v1/os/rollout").await
    }

    /// Start rolling `version` across the cluster.
    pub async fn os_rollout_start(
        &self,
        version: &str,
        channel_url: &str,
        allow_downgrade: bool,
    ) -> Result<serde_json::Value, RelishError> {
        self.post_json(
            "/v1/os/rollout/start",
            serde_json::json!({
                "version": version,
                "channel_url": channel_url,
                "allow_downgrade": allow_downgrade,
            })
            .to_string(),
        )
        .await
    }

    /// Where this node sends its boot logs (#2149): `{"target": …}`.
    pub async fn os_boot_logs(&self) -> Result<serde_json::Value, RelishError> {
        self.get_json("/v1/os/boot-logs").await
    }

    /// Send this node's boot logs to `target`, or stop for `None`.
    pub async fn os_boot_logs_set(
        &self,
        target: Option<crate::os::netlog::NetlogTarget>,
    ) -> Result<serde_json::Value, RelishError> {
        self.post_json(
            "/v1/os/boot-logs",
            serde_json::json!({ "target": target }).to_string(),
        )
        .await
    }

    /// The cluster's `[appliance]` settings (#2151).
    pub async fn os_settings(
        &self,
    ) -> Result<crate::appliance::settings::ApplianceSettings, RelishError> {
        self.get_typed_json("/v1/os/settings").await
    }

    /// Replace the cluster's `[appliance]` settings (cluster admin), and
    /// answer them as they now stand.
    pub async fn os_settings_set(
        &self,
        settings: &crate::appliance::settings::ApplianceSettings,
    ) -> Result<crate::appliance::settings::ApplianceSettings, RelishError> {
        let answer = self
            .post_json("/v1/os/settings", serde_json::json!(settings).to_string())
            .await?;
        serde_json::from_value(answer).map_err(|e| RelishError::ApiError {
            status: 0,
            body: format!("failed to parse response: {e}"),
        })
    }

    /// Resume a paused OS rollout; `skip_drain` names a node whose stalled
    /// drain it reboots without waiting on.
    pub async fn os_rollout_resume(
        &self,
        skip_drain: Option<&str>,
    ) -> Result<serde_json::Value, RelishError> {
        let body = match skip_drain {
            Some(node) => serde_json::json!({ "skip_drain": node }),
            None => serde_json::json!({}),
        };
        self.post_json("/v1/os/rollout/resume", body.to_string())
            .await
    }

    /// Abort the OS rollout.
    pub async fn os_rollout_abort(&self) -> Result<serde_json::Value, RelishError> {
        self.post_json("/v1/os/rollout/abort", "{}".to_string())
            .await
    }

    /// Ask the council for a CSR for `role`'s next intermediate (F04 R4).
    pub async fn ca_rotation_prepare(
        &self,
        role: crate::sesame::types::CaRole,
    ) -> Result<crate::sesame::ca_rotation::PreparedRotation, RelishError> {
        let body = serde_json::to_string(&crate::sesame::ca_rotation::RotationRole { role })
            .map_err(|e| RelishError::ApiError {
                status: 0,
                body: format!("failed to encode request: {e}"),
            })?;
        let response = self.post_json("/v1/ca/rotation/prepare", body).await?;
        serde_json::from_value(response).map_err(|e| RelishError::ApiError {
            status: 0,
            body: format!("failed to parse the prepared rotation: {e}"),
        })
    }

    /// Send the root-signed certificate and begin the rotation. Returns the
    /// council's message.
    pub async fn ca_rotation_begin(
        &self,
        signed: &crate::sesame::ca_rotation::SignedIntermediate,
    ) -> Result<String, RelishError> {
        let body = serde_json::to_string(signed).map_err(|e| RelishError::ApiError {
            status: 0,
            body: format!("failed to encode request: {e}"),
        })?;
        let response = self.post_json("/v1/ca/rotation/begin", body).await?;
        Ok(response["message"]
            .as_str()
            .unwrap_or("rotation begun")
            .to_string())
    }

    /// Retire the old CA of `role`. Returns the council's message.
    pub async fn ca_rotation_finalize(
        &self,
        role: crate::sesame::types::CaRole,
    ) -> Result<String, RelishError> {
        let body = serde_json::to_string(&crate::sesame::ca_rotation::RotationRole { role })
            .map_err(|e| RelishError::ApiError {
                status: 0,
                body: format!("failed to encode request: {e}"),
            })?;
        let response = self.post_json("/v1/ca/rotation/finalize", body).await?;
        Ok(response["message"]
            .as_str()
            .unwrap_or("rotation finalised")
            .to_string())
    }

    /// Sign workload JWTs with a new key (#709). The leader answers; a
    /// follower refuses with 421.
    pub async fn identity_rotate_signing_key(
        &self,
    ) -> Result<crate::sesame::oidc::RotatedSigningKey, RelishError> {
        let response = self
            .post_json("/v1/identity/signing-key/rotate", "{}".to_string())
            .await?;
        serde_json::from_value(response).map_err(|e| RelishError::ApiError {
            status: 0,
            body: format!("unexpected answer to a signing key rotation: {e}"),
        })
    }

    async fn get_json(&self, path: &str) -> Result<serde_json::Value, RelishError> {
        let url = format!("{}{path}", self.base_url);
        let response = self
            .http()?
            .get(&url)
            .send()
            .await
            .map_err(classify_error)?;
        let status = response.status().as_u16();
        if !response.status().is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(RelishError::ApiError { status, body });
        }
        response.json().await.map_err(|e| RelishError::ApiError {
            status: 0,
            body: format!("failed to parse response: {e}"),
        })
    }

    async fn post_json(&self, path: &str, body: String) -> Result<serde_json::Value, RelishError> {
        let url = format!("{}{path}", self.base_url);
        let response = self
            .http()?
            .post(&url)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body)
            .send()
            .await
            .map_err(classify_error)?;
        let status = response.status().as_u16();
        if !response.status().is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(RelishError::ApiError { status, body });
        }
        response
            .json()
            .await
            .or_else(|_| Ok(serde_json::Value::Null))
    }

    /// The cluster's GitOps configuration and sync status, as the node
    /// this client talks to sees it (#693).
    /// The cluster's policies and their generation (`GET /v1/policies`).
    pub async fn policies(&self) -> Result<crate::policy::PolicyListing, RelishError> {
        self.get_typed_json("/v1/policies").await
    }

    /// What the policies in force would now say about every committed app
    /// and job (`GET /v1/policies/audit`, #1119).
    pub async fn policy_audit(&self) -> Result<crate::policy::audit::PolicyAudit, RelishError> {
        self.get_typed_json("/v1/policies/audit").await
    }

    /// The live agent leases this caller's scope reaches (`GET /v1/leases`,
    /// #1686).
    pub async fn leases(&self) -> Result<crate::proposal::lease::LeaseListing, RelishError> {
        self.get_typed_json("/v1/leases").await
    }

    /// Take a lease, or renew one this caller holds. A lease someone else
    /// holds is a 409 whose body has `code: "lease_held"` and the `lease`.
    pub async fn lease_take(
        &self,
        request: &crate::proposal::lease::TakeLeaseRequest,
    ) -> Result<crate::proposal::lease::LeaseAnswer, RelishError> {
        self.lease_post("/v1/leases", request).await
    }

    /// Extend a lease this caller holds.
    pub async fn lease_renew(
        &self,
        request: &crate::proposal::lease::RenewLeaseRequest,
    ) -> Result<crate::proposal::lease::LeaseAnswer, RelishError> {
        self.lease_post("/v1/leases/renew", request).await
    }

    /// Give up a lease this caller holds.
    pub async fn lease_release(
        &self,
        request: &crate::proposal::lease::LeaseTargetRequest,
    ) -> Result<crate::proposal::lease::LeaseAnswer, RelishError> {
        self.lease_post("/v1/leases/release", request).await
    }

    /// End anyone's lease (deployer or above over the target; audited).
    pub async fn lease_break(
        &self,
        request: &crate::proposal::lease::LeaseTargetRequest,
    ) -> Result<crate::proposal::lease::LeaseAnswer, RelishError> {
        self.lease_post("/v1/leases/break", request).await
    }

    async fn lease_post<T: serde::Serialize>(
        &self,
        path: &str,
        request: &T,
    ) -> Result<crate::proposal::lease::LeaseAnswer, RelishError> {
        let body = serde_json::to_string(request).map_err(|error| RelishError::ApiError {
            status: 0,
            body: format!("failed to encode the request: {error}"),
        })?;
        let answer = self.post_json(path, body).await?;
        serde_json::from_value(answer).map_err(|error| RelishError::ApiError {
            status: 0,
            body: format!("failed to parse response: {error}"),
        })
    }

    /// Propose a change (`POST /v1/proposals`, #1682). With `dry_run`, the
    /// cluster answers the whole proposal without storing it. A refusal is
    /// an `ApiError` whose body carries a `code`: `lease_held`, `stale`,
    /// `guardrail`, `conflict` and so on.
    pub async fn propose(
        &self,
        request: &crate::proposal::ProposalRequest,
        dry_run: bool,
    ) -> Result<crate::proposal::view::ProposalView, RelishError> {
        let path = if dry_run {
            "/v1/proposals?dry_run=true"
        } else {
            "/v1/proposals"
        };
        self.proposal_post(path, request).await
    }

    /// Every proposal this caller's scope reaches, newest first.
    pub async fn proposals(&self) -> Result<crate::proposal::view::ProposalListing, RelishError> {
        self.get_typed_json("/v1/proposals").await
    }

    /// One proposal.
    pub async fn proposal(
        &self,
        id: u64,
    ) -> Result<crate::proposal::view::ProposalView, RelishError> {
        self.get_typed_json(&format!("/v1/proposals/{id}")).await
    }

    /// Withdraw a proposal this caller made.
    pub async fn withdraw_proposal(
        &self,
        id: u64,
    ) -> Result<crate::proposal::view::ProposalView, RelishError> {
        self.proposal_post(
            &format!("/v1/proposals/{id}/withdraw"),
            &serde_json::json!({}),
        )
        .await
    }

    /// Approve a proposal, which applies it (a person's token only).
    pub async fn approve_proposal(
        &self,
        id: u64,
    ) -> Result<crate::proposal::view::ProposalView, RelishError> {
        self.proposal_post(
            &format!("/v1/proposals/{id}/approve"),
            &serde_json::json!({}),
        )
        .await
    }

    /// Reject a proposal (a person's token only).
    pub async fn reject_proposal(
        &self,
        id: u64,
        reason: &str,
    ) -> Result<crate::proposal::view::ProposalView, RelishError> {
        self.proposal_post(
            &format!("/v1/proposals/{id}/reject"),
            &crate::proposal::view::RejectRequest {
                reason: reason.to_string(),
            },
        )
        .await
    }

    /// Undo an applied proposal directly (a person's token only).
    pub async fn undo_proposal(
        &self,
        id: u64,
    ) -> Result<crate::proposal::view::ProposalView, RelishError> {
        self.proposal_post(&format!("/v1/proposals/{id}/undo"), &serde_json::json!({}))
            .await
    }

    async fn proposal_post<T: serde::Serialize>(
        &self,
        path: &str,
        request: &T,
    ) -> Result<crate::proposal::view::ProposalView, RelishError> {
        let body = serde_json::to_string(request).map_err(|error| RelishError::ApiError {
            status: 0,
            body: format!("failed to encode the request: {error}"),
        })?;
        let answer = self.post_json(path, body).await?;
        serde_json::from_value(answer).map_err(|error| RelishError::ApiError {
            status: 0,
            body: format!("failed to parse response: {error}"),
        })
    }

    /// Delete a policy (admin only).
    /// The cluster's failover addresses (`GET /v1/addresses`, #2109).
    pub async fn addresses(&self) -> Result<crate::address::status::AddressListing, RelishError> {
        self.get_typed_json("/v1/addresses").await
    }

    /// What losing a node would do to every app (`GET /v1/resilience`,
    /// #631), from the leader's scheduler.
    pub async fn resilience(&self) -> Result<crate::cluster::resilience::Assessment, RelishError> {
        self.get_typed_json("/v1/resilience").await
    }

    /// Ask an address's holder to hand it over (`POST /v1/addresses/move`).
    pub async fn address_move(&self, name: &str, to: Option<&str>) -> Result<(), RelishError> {
        let name = name
            .parse::<crate::address::AddressName>()
            .map_err(|error| RelishError::ApiError {
                status: 0,
                body: error.to_string(),
            })?;
        let body = serde_json::to_string(&crate::address::types::MoveCommand {
            name,
            to: to.map(str::to_string),
        })
        .map_err(|error| RelishError::ApiError {
            status: 0,
            body: error.to_string(),
        })?;
        self.post_json("/v1/addresses/move", body).await.map(|_| ())
    }

    /// Remove an address (`POST /v1/addresses/{name}/delete`).
    pub async fn address_remove(&self, name: &str) -> Result<(), RelishError> {
        self.post_json(
            &format!("/v1/addresses/{}/delete", path_segment(name)?),
            String::new(),
        )
        .await
        .map(|_| ())
    }

    /// Ask the council to move one replica (`POST /v1/moves`, #657).
    pub async fn move_request(
        &self,
        command: &crate::moves::MoveCommand,
    ) -> Result<crate::moves::MoveRecord, RelishError> {
        let body = serde_json::to_string(command).map_err(|error| RelishError::ApiError {
            status: 0,
            body: error.to_string(),
        })?;
        let value = self.post_json("/v1/moves", body).await?;
        serde_json::from_value(value).map_err(|error| RelishError::ApiError {
            status: 0,
            body: format!("unexpected answer to a move: {error}"),
        })
    }

    /// Fail a standby-protected app over onto its standby now, on the
    /// operator's word that its home is off (`POST /v1/volumes/failover`,
    /// #2114).
    pub async fn volume_failover(
        &self,
        command: &crate::standby::failover::FailoverCommand,
    ) -> Result<crate::moves::MoveRecord, RelishError> {
        let body = serde_json::to_string(command).map_err(|error| RelishError::ApiError {
            status: 0,
            body: error.to_string(),
        })?;
        let value = self.post_json("/v1/volumes/failover", body).await?;
        serde_json::from_value(value).map_err(|error| RelishError::ApiError {
            status: 0,
            body: format!("unexpected answer to a failover: {error}"),
        })
    }

    /// Restore an app's volumes from archives (`POST /v1/moves/restore`,
    /// #2115).
    pub async fn restore_request(
        &self,
        command: &crate::moves::RestoreCommand,
    ) -> Result<crate::moves::MoveRecord, RelishError> {
        let body = serde_json::to_string(command).map_err(|error| RelishError::ApiError {
            status: 0,
            body: error.to_string(),
        })?;
        let value = self.post_json("/v1/moves/restore", body).await?;
        serde_json::from_value(value).map_err(|error| RelishError::ApiError {
            status: 0,
            body: format!("unexpected answer to a restore: {error}"),
        })
    }

    /// Start a recovery rehearsal (`POST /v1/rehearsals`, #632): the
    /// council creates the scratch copy's test lease and records the
    /// rehearsal running.
    pub async fn rehearsal_start(
        &self,
        start: &crate::rehearsal::RehearsalStart,
    ) -> Result<crate::rehearsal::RehearsalStarted, RelishError> {
        let body = serde_json::to_string(start).map_err(|error| RelishError::ApiError {
            status: 0,
            body: error.to_string(),
        })?;
        let value = self.post_json("/v1/rehearsals", body).await?;
        serde_json::from_value(value).map_err(|error| RelishError::ApiError {
            status: 0,
            body: format!("unexpected answer to a rehearsal: {error}"),
        })
    }

    /// Record how a rehearsal ended (`POST /v1/rehearsals/{id}/finish`).
    pub async fn rehearsal_finish(
        &self,
        id: &str,
        finish: &crate::rehearsal::RehearsalFinish,
    ) -> Result<crate::rehearsal::RehearsalRecord, RelishError> {
        let body = serde_json::to_string(finish).map_err(|error| RelishError::ApiError {
            status: 0,
            body: error.to_string(),
        })?;
        let value = self
            .post_json(
                &format!("/v1/rehearsals/{}/finish", path_segment(id)?),
                body,
            )
            .await?;
        serde_json::from_value(value).map_err(|error| RelishError::ApiError {
            status: 0,
            body: format!("unexpected answer to a rehearsal's end: {error}"),
        })
    }

    /// Every rehearsal the council keeps that this token may read
    /// (`GET /v1/rehearsals`), newest first.
    pub async fn rehearsals(&self) -> Result<crate::rehearsal::RehearsalListing, RelishError> {
        self.get_typed_json("/v1/rehearsals").await
    }

    /// Every move the cluster keeps (`GET /v1/moves`).
    pub async fn moves(&self) -> Result<crate::moves::MoveListing, RelishError> {
        self.get_typed_json("/v1/moves").await
    }

    /// Cancel a move before activation (`POST /v1/moves/{id}/cancel`).
    pub async fn move_cancel(&self, id: crate::moves::MoveId) -> Result<(), RelishError> {
        self.post_json(&format!("/v1/moves/{id}/cancel"), String::new())
            .await
            .map(|_| ())
    }

    /// Release a move's hold on its replica (`POST /v1/moves/{id}/resolve`).
    pub async fn move_resolve(&self, id: crate::moves::MoveId) -> Result<(), RelishError> {
        self.post_json(&format!("/v1/moves/{id}/resolve"), String::new())
            .await
            .map(|_| ())
    }

    pub async fn delete_policy(&self, name: &str) -> Result<(), RelishError> {
        self.post_json(
            &format!("/v1/policies/{}/delete", path_segment(name)?),
            String::new(),
        )
        .await
        .map(|_| ())
    }

    pub async fn gitops_status(&self) -> Result<crate::lettuce::types::GitOpsStatus, RelishError> {
        self.get_typed_json("/v1/gitops").await
    }

    /// The cluster's ACME settings, account and hosts (#1667).
    pub async fn acme_status(
        &self,
    ) -> Result<crate::wrapper::acme::status::AcmeStatus, RelishError> {
        self.get_typed_json("/v1/acme").await
    }

    /// Replace the cluster's ACME settings (admin only). Returns the
    /// server's warning, when the change reissues every certificate.
    pub async fn acme_settings_set(
        &self,
        settings: crate::wrapper::acme::AcmeSettings,
    ) -> Result<Option<String>, RelishError> {
        let body =
            serde_json::to_string(&crate::wrapper::acme::status::AcmeSettingsRequest { settings })
                .map_err(|error| RelishError::ApiError {
                    status: 0,
                    body: error.to_string(),
                })?;
        self.post_json("/v1/acme/settings", body)
            .await
            .map(|answer| {
                answer
                    .get("warning")
                    .and_then(|warning| warning.as_str())
                    .map(str::to_string)
            })
    }

    /// Replace the cluster's GitOps configuration, or turn GitOps off with
    /// `None` (admin only).
    pub async fn gitops_config_set(
        &self,
        config: Option<crate::lettuce::types::GitOpsConfig>,
    ) -> Result<(), RelishError> {
        let body = serde_json::to_string(&crate::lettuce::types::GitOpsConfigRequest { config })
            .map_err(|error| RelishError::ApiError {
                status: 0,
                body: error.to_string(),
            })?;
        self.post_json("/v1/gitops/config", body).await.map(|_| ())
    }
}

/// The query that asks the server to change a GitOps-managed app anyway.
fn force_query(force: bool) -> &'static str {
    if force { "?force=true" } else { "" }
}

/// The public-key route, for the cluster or one namespace. The namespace
/// is encoded, so a name carrying `&` can't add a query parameter.
fn secret_public_key_path(namespace: Option<&str>) -> String {
    match namespace {
        Some(namespace) => {
            let value: String =
                url::form_urlencoded::byte_serialize(namespace.as_bytes()).collect();
            format!("/v1/secret/public-key?namespace={value}")
        }
        None => "/v1/secret/public-key".to_string(),
    }
}

/// The `GET /v1/audit` path for `filter`.
fn audit_path(filter: &crate::bun::audit::AuditFilter, cluster: bool) -> String {
    let mut params = url::form_urlencoded::Serializer::new(String::new());
    if let Some(since) = filter.since {
        params.append_pair("since", &since.to_string());
    }
    if let Some(until) = filter.until {
        params.append_pair("until", &until.to_string());
    }
    if let Some(action) = &filter.action {
        params.append_pair("action", action);
    }
    if let Some(principal) = &filter.principal {
        params.append_pair("principal", principal);
    }
    if let Some(app) = &filter.app {
        params.append_pair("app", app);
    }
    if let Some(namespace) = &filter.namespace {
        params.append_pair("namespace", namespace);
    }
    if let Some(kind) = filter.principal_kind {
        params.append_pair("principal_kind", kind.as_str());
    }
    if let Some(proposal) = filter.proposal {
        params.append_pair("proposal", &proposal.to_string());
    }
    if let Some(limit) = filter.limit {
        params.append_pair("limit", &limit.to_string());
    }
    if cluster {
        params.append_pair("cluster", "true");
    }
    format!("/v1/audit?{}", params.finish())
}

/// The API's own sentence from an error body (its JSON `error` field), or
/// the body as it came when it has none.
fn api_sentence(body: String) -> String {
    match serde_json::from_str::<serde_json::Value>(&body) {
        Ok(answer) => match answer["error"].as_str() {
            Some(sentence) => sentence.to_string(),
            None => body,
        },
        Err(_) => body,
    }
}

/// An answer arrived and isn't one this binary can read.
fn unparsed_response(error: impl std::fmt::Display) -> RelishError {
    RelishError::ApiError {
        status: 0,
        body: format!("failed to parse response: {error}"),
    }
}

/// Why a command that changes the cluster went no further: the node's test
/// policy has fields this `relish` doesn't know, so it can't tell what the
/// node forbids. At the first read nothing has changed yet; at a mid-run
/// refresh, earlier cases have already run
/// ([`BunClient::capabilities_for_change`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnreadTestPolicy {
    /// The node that answered.
    pub node_id: String,
    /// The version that node runs.
    pub node_version: String,
    /// The fields, as `test_policy.<key>`.
    pub fields: Vec<String>,
}

impl std::fmt::Display for UnreadTestPolicy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let settings = if self.fields.len() == 1 {
            "a setting"
        } else {
            "settings"
        };
        write!(
            f,
            "the test policy on node {node} ({version}) has {settings} this relish ({relish}) \
             doesn't know: {fields}. It may forbid this run, so relish went no further; \
             upgrade relish to {version} and run this again",
            relish = env!("CARGO_PKG_VERSION"),
            node = self.node_id,
            version = self.node_version,
            fields = self.fields.join(", "),
        )
    }
}

impl std::error::Error for UnreadTestPolicy {}

/// A stand-in for a node one release on, for tests of what this `relish`
/// does when the node it talks to names things it doesn't know (#3404).
#[cfg(test)]
pub(crate) mod newer_node {
    use std::sync::{Arc, Mutex};

    /// The node's address, and every request it has received.
    pub(crate) struct NewerNode {
        pub(crate) address: String,
        requests: Arc<Mutex<Vec<String>>>,
        server: tokio::task::JoinHandle<()>,
    }

    impl NewerNode {
        /// Each request so far, as `METHOD path`, in arrival order.
        pub(crate) fn requests(&self) -> Vec<String> {
            self.requests.lock().unwrap().clone()
        }
    }

    impl Drop for NewerNode {
        fn drop(&mut self) {
            self.server.abort();
        }
    }

    /// What a node one release on might answer at `/v1/capabilities`: this
    /// binary's own report, plus a top-level field, a capability, an
    /// operation (in both lists) and an endpoint this binary has no name
    /// for. None of those stops any command.
    pub(crate) fn report(node_id: &str) -> serde_json::Value {
        use crate::bun::capabilities::{
            CAPABILITY_SCHEMA_VERSION, ClusterCapabilities, StaticCapabilities, WiredSubsystems,
        };
        let report = ClusterCapabilities::derive(
            &StaticCapabilities {
                node_id: node_id.to_string(),
                container_runtime: "process".to_string(),
                ..StaticCapabilities::default()
            },
            &WiredSubsystems {
                metrics: true,
                ..WiredSubsystems::default()
            },
        );
        let mut document = serde_json::to_value(report).unwrap();
        document["schema_version"] = (CAPABILITY_SCHEMA_VERSION + 1).into();
        document["version"] = "9.9.9".into();
        document["added_by_a_later_release"] = true.into();
        let mut capability = document["capabilities"][0].clone();
        capability["capability"] = "teleportation".into();
        document["capabilities"]
            .as_array_mut()
            .unwrap()
            .push(capability);
        let mut operation = document["operations"][0].clone();
        operation["operation"] = "bend_time".into();
        document["operations"]
            .as_array_mut()
            .unwrap()
            .push(operation);
        document["test_policy"]["allowed_operations"] =
            serde_json::json!(["provision_isolated_workloads", "bend_time"]);
        document["service_endpoints"]["dashboard"] = "http://10.0.0.1:7070".into();
        document
    }

    /// [`report`] whose policy also has a field this binary doesn't know:
    /// the one thing that stops a command that changes the cluster.
    pub(crate) fn report_with_a_new_policy_field(node_id: &str) -> serde_json::Value {
        let mut document = report(node_id);
        document["test_policy"]["forbidden_hours"] = serde_json::json!(["09:00-17:00"]);
        document
    }

    /// Serve `local` at `/v1/capabilities`, and at
    /// `/v1/capabilities/cluster` a view that holds it unfiltered (as the
    /// node asked writes its own report) beside a peer's and a peer that
    /// didn't answer. Every other request is recorded and answered 404.
    pub(crate) async fn serve(local: serde_json::Value) -> NewerNode {
        let cluster = serde_json::json!({
            "schema_version": local["schema_version"],
            "collected_by": "node-1",
            "observed_at_unix_ms": 1,
            "deadline_at_unix_ms": 2,
            "added_by_a_later_release": true,
            "nodes": [
                { "status": "evidence", "node_id": "node-1", "address": "local",
                  "report": local },
                { "status": "evidence", "node_id": "node-2", "address": "10.0.0.2:9117",
                  "report": report("node-2"), "unread": ["capability warp_drive"] },
                { "status": "unknown", "node_id": "node-3", "address": "10.0.0.3:9117",
                  "reason": "timed out" },
            ],
        });
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = requests.clone();
        let router = axum::Router::new().fallback(move |request: axum::extract::Request| {
            let path = request.uri().path().to_string();
            seen.lock()
                .unwrap()
                .push(format!("{} {path}", request.method()));
            let answer = match (request.method().as_str(), path.as_str()) {
                ("GET", "/v1/capabilities") => Some(local.clone()),
                ("GET", "/v1/capabilities/cluster") => Some(cluster.clone()),
                _ => None,
            };
            async move {
                use axum::response::IntoResponse;
                match answer {
                    Some(document) => axum::Json(document).into_response(),
                    None => axum::http::StatusCode::NOT_FOUND.into_response(),
                }
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        NewerNode {
            address,
            requests,
            server,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::StreamExt;
    use std::sync::{Arc, Mutex};

    /// A client relish couldn't set up says why, not "API error (status
    /// 0)", which reads as if the cluster answered (#2162).
    #[tokio::test]
    async fn an_unusable_client_reports_its_reason_not_an_api_error() {
        let client = BunClient::unusable(
            "https://127.0.0.1:9",
            None,
            "the relish context for lab can't be used".to_string(),
        );
        let error = client.nodes().await.unwrap_err();
        assert!(matches!(error, RelishError::ClientConfig(_)), "{error:?}");
        assert_eq!(
            error.to_string(),
            "the relish context for lab can't be used"
        );
    }

    #[test]
    fn the_audit_query_carries_the_app_filter() {
        let filter = crate::bun::audit::AuditFilter {
            app: Some("web&co".to_string()),
            ..Default::default()
        };
        assert_eq!(audit_path(&filter, false), "/v1/audit?app=web%26co");
    }

    #[test]
    fn the_public_key_path_names_an_encoded_namespace() {
        assert_eq!(secret_public_key_path(None), "/v1/secret/public-key");
        assert_eq!(
            secret_public_key_path(Some("team-a")),
            "/v1/secret/public-key?namespace=team-a"
        );
        assert_eq!(
            secret_public_key_path(Some("a&b")),
            "/v1/secret/public-key?namespace=a%26b"
        );
    }

    /// Serve `/v1/rollback/web/default` as an SSE stream of `beats`
    /// keep-alive comments, `interval` apart, then end it.
    async fn trickling_rollback_server(beats: usize, interval: std::time::Duration) -> String {
        slow_rollback_server(std::time::Duration::ZERO, beats, interval).await
    }

    /// [`trickling_rollback_server`], answering only after `before_headers`,
    /// as the agent does while it binds images ahead of the stream.
    async fn slow_rollback_server(
        before_headers: std::time::Duration,
        beats: usize,
        interval: std::time::Duration,
    ) -> String {
        let app = axum::Router::new().route(
            "/v1/rollback/web/default",
            axum::routing::post(move || async move {
                tokio::time::sleep(before_headers).await;
                let stream = futures_util::stream::unfold(0, move |sent| async move {
                    if sent == beats {
                        return None;
                    }
                    tokio::time::sleep(interval).await;
                    Some((
                        Ok::<_, std::convert::Infallible>(": keep-alive\n\n".to_string()),
                        sent + 1,
                    ))
                });
                axum::response::Response::builder()
                    .header("content-type", "text/event-stream")
                    .body(axum::body::Body::from_stream(stream))
                    .unwrap()
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        format!("http://{address}")
    }

    fn client_with_timeouts(url: &str, request_ms: u64, stream_idle_ms: u64) -> BunClient {
        client_with_deadline(url, request_ms, stream_idle_ms, 60_000)
    }

    fn client_with_deadline(
        url: &str,
        request_ms: u64,
        stream_idle_ms: u64,
        deploy_ms: u64,
    ) -> BunClient {
        BunClient::build_with_timeouts(
            url,
            None,
            None,
            ClientTimeouts {
                request: std::time::Duration::from_millis(request_ms),
                stream_idle: std::time::Duration::from_millis(stream_idle_ms),
                deploy_stream: std::time::Duration::from_millis(deploy_ms),
            },
        )
    }

    /// The work before the stream starts (binding images, a job's apply)
    /// gets the ordinary request time, not the stream's silence limit.
    #[tokio::test]
    async fn the_wait_for_a_stream_to_start_gets_the_request_timeout() {
        let url = slow_rollback_server(
            std::time::Duration::from_millis(600),
            1,
            std::time::Duration::from_millis(10),
        )
        .await;
        let client = client_with_timeouts(&url, 5_000, 200);
        client.rollback("web", "default").await.unwrap();
    }

    /// Keep-alives can't hold a wedged deploy's stream open for ever: the
    /// command stops at the deploy deadline, and says so.
    #[tokio::test]
    async fn a_deploy_stream_stops_at_its_deadline() {
        let url = trickling_rollback_server(100, std::time::Duration::from_millis(50)).await;
        let client = client_with_deadline(&url, 5_000, 2_000, 400);
        let started = std::time::Instant::now();
        let error = client.rollback("web", "default").await.unwrap_err();
        assert!(
            matches!(error, RelishError::DeployStreamDeadline { .. }),
            "{error:?}"
        );
        assert!(
            error.to_string().contains("may still be running"),
            "{error}"
        );
        assert!(started.elapsed() < std::time::Duration::from_secs(3));
    }

    /// A deploy's progress stream (and a followed log) runs past the request
    /// deadline as long as the agent keeps talking.
    #[tokio::test]
    async fn a_stream_that_keeps_talking_outlives_the_request_timeout() {
        let url = trickling_rollback_server(8, std::time::Duration::from_millis(100)).await;
        let client = client_with_timeouts(&url, 300, 2_000);
        client.rollback("web", "default").await.unwrap();
    }

    /// An agent that goes quiet mid-stream still ends the command.
    #[tokio::test]
    async fn a_silent_stream_times_out() {
        let url = trickling_rollback_server(1, std::time::Duration::from_secs(30)).await;
        let client = client_with_timeouts(&url, 60_000, 300);
        let started = std::time::Instant::now();
        let error = client.rollback("web", "default").await.unwrap_err();
        assert!(matches!(error, RelishError::RequestTimeout), "{error:?}");
        assert!(started.elapsed() < std::time::Duration::from_secs(10));
    }

    /// A name that isn't a DNS label never reaches a URL: `..` would climb
    /// to another route and `?` would start a query.
    #[tokio::test]
    async fn names_that_would_reroute_a_request_are_refused() {
        // Nothing listens here: a refused name must fail before any request.
        let client = BunClient::new_with_token("http://127.0.0.1:1", None);
        let error = client.stop("../delete/web", "default").await.unwrap_err();
        assert!(
            matches!(&error, RelishError::InvalidName { kind: NameKind::App, name } if name == "../delete/web"),
            "{error:?}"
        );
        let error = client
            .delete("web", "default?force=true")
            .await
            .unwrap_err();
        assert!(
            matches!(
                error,
                RelishError::InvalidName {
                    kind: NameKind::Namespace,
                    ..
                }
            ),
            "{error:?}"
        );
        for (app, namespace) in [("web", ".."), ("", "default"), ("Web", "default")] {
            assert!(
                app_path("/v1/stop", app, namespace).is_err(),
                "{app}/{namespace}"
            );
        }
        assert_eq!(
            app_path("/v1/stop", "web-2", "team-a").unwrap(),
            "/v1/stop/web-2/team-a"
        );
    }

    /// A service or policy name goes into its path as one segment too.
    #[tokio::test]
    async fn service_and_policy_names_stay_one_path_segment() {
        let client = BunClient::new_with_token("http://127.0.0.1:1", None);
        for name in ["..", "."] {
            assert!(
                matches!(
                    client.resolve(name).await,
                    Err(RelishError::InvalidFlag { .. })
                ),
                "{name}"
            );
            assert!(
                matches!(
                    client.delete_policy(name).await,
                    Err(RelishError::InvalidFlag { .. })
                ),
                "{name}"
            );
        }
    }

    #[test]
    fn a_snapshot_name_is_one_encoded_segment() {
        assert_eq!(
            path_segment("nightly 1/2?x").unwrap(),
            "nightly%201%2F2%3Fx"
        );
        assert_eq!(path_segment("v1.2_a~b").unwrap(), "v1.2_a~b");
        for dots in ["", ".", ".."] {
            assert!(path_segment(dots).is_err(), "{dots:?}");
        }
    }

    /// A refused token request: the error carries the API's own sentence,
    /// not its JSON, so a person reads what the manual quotes.
    #[tokio::test]
    async fn a_refused_token_request_reads_as_the_apis_sentence() {
        let app = axum::Router::new()
            .route(
                "/v1/token/create",
                axum::routing::post(|| async {
                    (
                        axum::http::StatusCode::CONFLICT,
                        axum::Json(serde_json::json!({
                            "error": "refusing to create the first API token: no master key"
                        })),
                    )
                }),
            )
            .route(
                "/v1/token/rotate",
                axum::routing::post(|| async {
                    (axum::http::StatusCode::BAD_GATEWAY, "upstream gone")
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client =
            BunClient::new_with_token(&format!("http://{}", listener.local_addr().unwrap()), None);
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let request = TokenRequest {
            name: "ci".into(),
            role: "deployer".into(),
            apps: None,
            namespaces: None,
            lifetime: TokenLifetime::Default,
            inherit_permissions: false,
            agent: false,
            faults: false,
        };
        let refused = client.token_create(&request).await.unwrap_err();
        // A body that isn't JSON comes through as it was.
        let raw = client.token_rotate("ci", None).await.unwrap_err();
        server.abort();
        assert!(
            matches!(&refused, RelishError::ApiError { status: 409, .. }),
            "{refused:?}"
        );
        assert_eq!(
            refused.to_string(),
            "API error (status 409): refusing to create the first API token: no master key"
        );
        assert_eq!(raw.to_string(), "API error (status 502): upstream gone");
    }

    /// D34: a command that ran and failed is an answer, not an HTTP error.
    #[tokio::test]
    async fn exec_returns_the_remote_exit_code() {
        let app = axum::Router::new().route(
            "/v1/exec/web/default",
            axum::routing::post(|| async {
                axum::Json(serde_json::json!({"output": "boom\n", "exit_code": 3}))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client =
            BunClient::new_with_token(&format!("http://{}", listener.local_addr().unwrap()), None);
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let result = client.exec("web", "default", &["false".into()]).await;
        server.abort();
        assert_eq!(
            result.unwrap(),
            crate::grill::ExecOutput {
                output: "boom\n".into(),
                exit_code: 3,
                start_failure: None,
            }
        );
    }

    /// #2128: a caller's exec timeout travels in the request, in whole
    /// seconds, and a caller without one sends none.
    #[tokio::test]
    async fn exec_with_timeout_sends_the_timeout_in_seconds() {
        let bodies = std::sync::Arc::new(tokio::sync::Mutex::new(Vec::new()));
        let recorded = bodies.clone();
        let app = axum::Router::new().route(
            "/v1/exec/web/default",
            axum::routing::post(move |axum::Json(body): axum::Json<serde_json::Value>| {
                let recorded = recorded.clone();
                async move {
                    recorded.lock().await.push(body);
                    axum::Json(serde_json::json!({"output": "", "exit_code": 0}))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client =
            BunClient::new_with_token(&format!("http://{}", listener.local_addr().unwrap()), None);
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let command = ["true".to_string()];
        client
            .exec_with_timeout(
                "web",
                "default",
                &command,
                Some(std::time::Duration::from_secs(60)),
            )
            .await
            .unwrap();
        client.exec("web", "default", &command).await.unwrap();
        server.abort();
        let bodies = bodies.lock().await;
        assert_eq!(bodies[0]["timeout_seconds"], 60);
        assert!(bodies[1].get("timeout_seconds").is_none(), "{}", bodies[1]);
    }

    #[test]
    fn explicit_ca_constructor_refuses_invalid_trust_material() {
        assert!(
            BunClient::new_with_ca("https://127.0.0.1:9117", None, b"not a certificate").is_err()
        );
    }

    /// Serve `DELETE /v1/fault/{id}` answering 504 "not yet released" to the
    /// first `pending` calls, then 200. Returns the base URL and call count.
    async fn serve_fault_clear(pending: usize) -> (String, Arc<Mutex<usize>>) {
        use axum::{Router, http::StatusCode, routing::delete};
        let calls = Arc::new(Mutex::new(0usize));
        let seen = Arc::clone(&calls);
        let app = Router::new().route(
            "/v1/fault/{id}",
            delete(move || {
                let seen = Arc::clone(&seen);
                async move {
                    let call = {
                        let mut calls = seen.lock().unwrap();
                        *calls += 1;
                        *calls
                    };
                    if call <= pending {
                        (
                            StatusCode::GATEWAY_TIMEOUT,
                            axum::Json(serde_json::json!({
                                "error": "fault 1 is reversed on this node, but the cluster has \
                                          not yet released its reservation; retry the clear \
                                          before injecting again"
                            })),
                        )
                    } else {
                        (
                            StatusCode::OK,
                            axum::Json(serde_json::json!({ "message": "cleared fault 1" })),
                        )
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (format!("http://{address}"), calls)
    }

    /// The server reverses the fault, then answers 504 while the leader has
    /// not yet released the node-fault reservation and asks for a retry. A
    /// clear is idempotent, so the client asks again rather than failing.
    #[tokio::test]
    async fn fault_clear_retries_until_the_reservation_is_released() {
        let (base, calls) = serve_fault_clear(2).await;
        let client = BunClient::new_with_token(&base, None);
        let message = client.clear_fault(1, Some("node-2"), false).await.unwrap();
        assert_eq!(message, "cleared fault 1");
        assert_eq!(*calls.lock().unwrap(), 3);
    }

    #[tokio::test]
    async fn fault_clear_gives_up_on_a_reservation_that_is_never_released() {
        let (base, calls) = serve_fault_clear(usize::MAX).await;
        let client = BunClient::new_with_token(&base, None);
        let error = client
            .clear_fault_within(
                1,
                Some("node-2"),
                false,
                std::time::Duration::from_millis(300),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(&error, RelishError::ApiError { status: 504, body } if body.contains("retry the clear")),
            "{error:?}"
        );
        assert!(*calls.lock().unwrap() >= 1);
    }

    #[tokio::test]
    async fn malformed_bearer_is_an_error_instead_of_an_anonymous_request() {
        let client = BunClient::new_with_token("http://127.0.0.1:9", Some("bad\nheader"));
        let error = client.health().await.unwrap_err();
        assert!(matches!(error, RelishError::ClientConfig(reason) if reason.contains("bearer")));
    }

    #[tokio::test]
    async fn deployment_errors_preserve_unicode_across_network_chunks() {
        use axum::{Router, routing::post};
        let message = "cannot deploy café 🍔";
        let event = format!(
            "data: {}\n\n",
            serde_json::to_string(&ApplyEvent::Error {
                status: None,
                message: message.to_string(),
            })
            .unwrap()
        );
        let split = event.find('é').unwrap() + 1;
        let chunks = vec![
            event.as_bytes()[..split].to_vec(),
            event.as_bytes()[split..].to_vec(),
        ];
        let handler = move || {
            let chunks = chunks.clone();
            async move {
                let stream = futures_util::stream::iter(chunks).then(|chunk| async move {
                    tokio::time::sleep(std::time::Duration::from_millis(30)).await;
                    Ok::<_, std::io::Error>(chunk)
                });
                axum::body::Body::from_stream(stream)
            }
        };
        let app = Router::new()
            .route("/v1/apply", post(handler.clone()))
            .route("/v1/rollback/web/default", post(handler));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = BunClient::new_with_token(&format!("http://{address}"), None);
        let applied = client.apply(&Config::default()).await.unwrap_err();
        let rolled_back = client.rollback("web", "default").await.unwrap_err();
        server.abort();
        for error in [applied, rolled_back] {
            assert!(matches!(error, RelishError::ApiError { body, .. } if body == message));
        }
    }

    /// `scale` posts the count (and the one the caller saw, when given) as
    /// JSON, with `force` as the query, and reads the answer as an apply's
    /// stream: an error event is the result (#2176).
    #[tokio::test]
    async fn scale_posts_the_count_and_reads_the_stream() {
        use axum::{Router, routing::post};
        let seen: Arc<Mutex<Vec<(String, String)>>> = Arc::default();
        let recorder = Arc::clone(&seen);
        let handler = move |uri: axum::http::Uri, body: String| {
            let recorder = Arc::clone(&recorder);
            async move {
                let refuse = body.contains("\"replicas\":9");
                recorder.lock().unwrap().push((uri.to_string(), body));
                let event = if refuse {
                    ApplyEvent::Error {
                        message: "refused by the cluster".into(),
                        status: None,
                    }
                } else {
                    ApplyEvent::Progress {
                        message: "app web: committed to the cluster".into(),
                    }
                };
                format!("data: {}\n\n", serde_json::to_string(&event).unwrap())
            }
        };
        let app = Router::new().route("/v1/scale/web/default", post(handler));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = BunClient::new_with_token(&format!("http://{address}"), None);

        client
            .scale("web", "default", 3, None, false)
            .await
            .unwrap();
        client
            .scale("web", "default", 4, Some(3), true)
            .await
            .unwrap();
        let refused = client
            .scale("web", "default", 9, None, false)
            .await
            .unwrap_err();
        server.abort();
        assert!(
            matches!(&refused, RelishError::ApiError { body, .. } if body == "refused by the cluster"),
            "{refused:?}"
        );
        let seen = seen.lock().unwrap().clone();
        let bodies: Vec<serde_json::Value> = seen
            .iter()
            .map(|(_, body)| serde_json::from_str(body).unwrap())
            .collect();
        assert_eq!(seen[0].0, "/v1/scale/web/default");
        assert_eq!(bodies[0], serde_json::json!({ "replicas": 3 }));
        assert_eq!(seen[1].0, "/v1/scale/web/default?force=true");
        assert_eq!(
            bodies[1],
            serde_json::json!({ "replicas": 4, "current_replicas": 3 })
        );
    }

    /// Serve `data` as the one event of every apply and rollback stream, and
    /// return the errors `relish apply` and `relish rollback` end with.
    async fn stream_errors_for(data: &str) -> Vec<RelishError> {
        use axum::{Router, routing::post};
        let event = format!("data: {data}\n\n");
        let handler = move || {
            let event = event.clone();
            async move { event }
        };
        let app = Router::new()
            .route("/v1/apply", post(handler.clone()))
            .route("/v1/rollback/web/default", post(handler));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = BunClient::new_with_token(&format!("http://{address}"), None);
        let applied = client.apply(&Config::default()).await.unwrap_err();
        let rolled_back = client.rollback("web", "default").await.unwrap_err();
        server.abort();
        vec![applied, rolled_back]
    }

    /// #2157: a stream's error names the status the server gave it, not 500.
    #[tokio::test]
    async fn a_streamed_error_reports_the_status_it_carries() {
        let data = serde_json::to_string(&ApplyEvent::Error {
            message: "burger:v1 isn't in this cluster's registry (Pickle)".into(),
            status: Some(404),
        })
        .unwrap();

        for error in stream_errors_for(&data).await {
            assert_eq!(
                error.to_string(),
                "API error (status 404): burger:v1 isn't in this cluster's registry (Pickle)"
            );
        }
    }

    /// A server from before #2157 sends no status: relish says 500, as it did.
    #[tokio::test]
    async fn a_streamed_error_with_no_status_still_reports_500() {
        for error in stream_errors_for(r#"{"type":"Error","message":"boom"}"#).await {
            assert_eq!(error.to_string(), "API error (status 500): boom");
        }
    }

    /// Serve one canned `/v1/logs/query` answer and return what `relish logs`
    /// prints for it.
    async fn render_queried_logs(entries: Vec<crate::ketchup::types::LogEntry>) -> String {
        use axum::{Json, Router, routing::get};
        let result = crate::ketchup::types::LogQueryResult {
            entries,
            node_count: 1,
            warnings: vec![],
        };
        let app = Router::new().route(
            "/v1/logs/query/{app}/{namespace}",
            get(move || {
                let result = result.clone();
                async move { Json(result) }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = BunClient::new_with_token(&format!("http://{address}"), None);
        let output = client
            .logs("soak-redis-client", "default", &LogOptions::default())
            .await
            .unwrap();
        server.abort();
        output
    }

    /// Serve a `/v1/logs/query` answer (`None` answers 500, as a store that
    /// couldn't be asked) beside an agent capture endpoint answering
    /// `capture` with `capture_status`, and return what `relish logs` gets.
    async fn logs_with_capture(
        stored: Option<Vec<crate::ketchup::types::LogEntry>>,
        capture_status: axum::http::StatusCode,
        capture: &'static str,
        options: LogOptions,
    ) -> Result<String, RelishError> {
        use axum::{Json, Router, response::IntoResponse, routing::get};
        let app = Router::new()
            .route(
                "/v1/logs/query/{app}/{namespace}",
                get(move || {
                    let stored = stored.clone();
                    async move {
                        match stored {
                            Some(entries) => Json(crate::ketchup::types::LogQueryResult {
                                entries,
                                node_count: 1,
                                warnings: vec![],
                            })
                            .into_response(),
                            None => axum::http::StatusCode::INTERNAL_SERVER_ERROR.into_response(),
                        }
                    }
                }),
            )
            .route(
                "/v1/logs/{app}/{namespace}",
                get(move || async move {
                    if capture_status.is_success() {
                        Json(serde_json::json!({ "logs": capture })).into_response()
                    } else {
                        (
                            capture_status,
                            Json(
                                serde_json::json!({"error": "no local capture for this workload"}),
                            ),
                        )
                            .into_response()
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = BunClient::new_with_token(&format!("http://{address}"), None);
        let output = client.logs("quiet", "default", &options).await;
        server.abort();
        output
    }

    /// #1515: an app quiet for the last five minutes has nothing in the
    /// store's window. The capture can't tell old lines from new, so falling
    /// back to it printed everything it still held.
    #[tokio::test]
    async fn since_on_a_quiet_app_prints_nothing_from_the_old_capture() {
        let options = LogOptions {
            start: Some(1_750_000_000),
            ..LogOptions::default()
        };
        let output = logs_with_capture(
            Some(vec![]),
            axum::http::StatusCode::OK,
            "an hour old\nolder still",
            options,
        )
        .await
        .unwrap();
        assert_eq!(output, "");
    }

    #[tokio::test]
    async fn since_prints_the_stored_lines_inside_the_window() {
        let options = LogOptions {
            start: Some(1),
            ..LogOptions::default()
        };
        let output = logs_with_capture(
            Some(vec![queried(2_000_000_000, "quiet-0", "fresh")]),
            axum::http::StatusCode::OK,
            "an hour old\nfresh",
            options,
        )
        .await
        .unwrap();
        assert_eq!(output, "fresh");
    }

    /// #1515: the store answered for the whole cluster; this node simply
    /// holds no capture of the app, which isn't an error.
    #[tokio::test]
    async fn a_node_without_the_capture_is_not_an_error_once_the_store_answered() {
        let output = logs_with_capture(
            Some(vec![]),
            axum::http::StatusCode::NOT_FOUND,
            "",
            LogOptions::default(),
        )
        .await
        .unwrap();
        assert_eq!(output, "");
    }

    #[tokio::test]
    async fn a_missing_capture_is_an_error_when_the_store_did_not_answer() {
        let error = logs_with_capture(
            None,
            axum::http::StatusCode::NOT_FOUND,
            "",
            LogOptions::default(),
        )
        .await
        .unwrap_err();
        assert!(matches!(error, RelishError::ApiError { status: 404, .. }));
    }

    #[tokio::test]
    async fn an_unwindowed_query_still_reads_the_capture_when_the_store_is_empty() {
        let output = logs_with_capture(
            Some(vec![]),
            axum::http::StatusCode::OK,
            "not stored yet",
            LogOptions::default(),
        )
        .await
        .unwrap();
        assert_eq!(output, "not stored yet");
    }

    fn queried(sequence: u64, instance: &str, line: &str) -> crate::ketchup::types::LogEntry {
        crate::ketchup::types::LogEntry {
            timestamp: sequence / 1_000_000_000,
            sequence,
            instance: Some(instance.to_string()),
            node: None,
            stream: crate::ketchup::types::LogStream::Stdout,
            line: line.to_string(),
        }
    }

    fn stored_on(
        node: &str,
        entry: crate::ketchup::types::LogEntry,
    ) -> crate::ketchup::types::LogEntry {
        crate::ketchup::types::LogEntry {
            node: Some(node.to_string()),
            ..entry
        }
    }

    #[tokio::test]
    async fn logs_from_one_instance_print_bare() {
        let output = render_queried_logs(vec![
            queried(1, "soak-redis-client-0", "INCR 1"),
            queried(2, "soak-redis-client-0", "INCR 2"),
        ])
        .await;
        assert_eq!(output, "INCR 1\nINCR 2");
    }

    /// V02 soak: during a rolling deploy two instances INCR the same counter,
    /// and an unlabelled tail read as one client stepping by two.
    #[tokio::test]
    async fn logs_from_several_instances_name_each_line_s_instance() {
        let output = render_queried_logs(vec![
            queried(1, "soak-redis-client-0", "INCR 3550"),
            queried(2, "soak-redis-client-1", "INCR 3551"),
            queried(3, "soak-redis-client-0", "INCR 3552"),
        ])
        .await;
        assert_eq!(
            output,
            "[soak-redis-client-0] INCR 3550\n\
             [soak-redis-client-1] INCR 3551\n\
             [soak-redis-client-0] INCR 3552"
        );
    }

    /// V02 soak, 28 Sep 2026: an upgrade walk moved `soak-redis-client-0`
    /// to another node under the same name. Both runs' lines looked like one
    /// instance's, so ordering them by two nodes' clocks read as the client
    /// going backwards. The same name on two nodes gets the node in its label.
    #[tokio::test]
    async fn one_instance_on_two_nodes_names_each_line_s_node() {
        let output = render_queried_logs(vec![
            stored_on("rb-2", queried(1, "soak-redis-client-0", "INCR 11630")),
            stored_on("rb-3", queried(2, "soak-redis-client-0", "INCR 11632")),
            stored_on("rb-2", queried(3, "soak-redis-client-0", "INCR 11631")),
            stored_on("rb-3", queried(4, "soak-redis-client-0", "INCR 11633")),
        ])
        .await;
        assert_eq!(
            output,
            "[soak-redis-client-0@rb-2] INCR 11630\n\
             [soak-redis-client-0@rb-3] INCR 11632\n\
             [soak-redis-client-0@rb-2] INCR 11631\n\
             [soak-redis-client-0@rb-3] INCR 11633"
        );
    }

    /// One instance on one node prints bare even though the cross-node query
    /// names the node, and several instances keep their short labels.
    #[tokio::test]
    async fn the_node_stays_out_of_labels_it_does_not_disambiguate() {
        let output = render_queried_logs(vec![
            stored_on("rb-2", queried(1, "soak-redis-client-0", "INCR 1")),
            stored_on("rb-2", queried(2, "soak-redis-client-0", "INCR 2")),
        ])
        .await;
        assert_eq!(output, "INCR 1\nINCR 2");
        let output = render_queried_logs(vec![
            stored_on("rb-2", queried(1, "soak-redis-client-0", "INCR 3550")),
            stored_on("rb-3", queried(2, "soak-redis-client-1", "INCR 3551")),
        ])
        .await;
        assert_eq!(
            output,
            "[soak-redis-client-0] INCR 3550\n[soak-redis-client-1] INCR 3551"
        );
    }

    #[tokio::test]
    async fn health_rejects_http_errors_and_unrelated_services() {
        use axum::{Router, routing::get};
        for (status, body) in [
            (404, r#"{"status":"ok"}"#),
            (500, r#"{"status":"ok"}"#),
            (200, "welcome to another server"),
            (200, r#"{"status":"starting"}"#),
        ] {
            let app =
                Router::new().route(
                    "/v1/health",
                    get(move || async move {
                        (axum::http::StatusCode::from_u16(status).unwrap(), body)
                    }),
                );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let client = BunClient::new_with_token(&format!("http://{address}"), None);
            let result = client.health().await;
            server.abort();
            assert!(result.is_err(), "accepted HTTP {status}: {body}");
        }
    }

    #[tokio::test]
    async fn health_accepts_the_bun_liveness_response() {
        let app = axum::Router::new().route(
            "/v1/health",
            axum::routing::get(|| async { axum::Json(serde_json::json!({"status": "ok"})) }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = BunClient::new_with_token(&format!("http://{address}"), None);
        let result = client.health().await;
        server.abort();
        result.unwrap();
    }

    /// PEM-encode a DER certificate for `reqwest::Certificate::from_pem`.
    fn pem_cert(der: &[u8]) -> Vec<u8> {
        pem::encode(&pem::Pem::new("CERTIFICATE", der.to_vec())).into_bytes()
    }

    /// Serve `GET /v1/health` over TLS with `identity`'s cert on an ephemeral
    /// port. Returns the address; the task ends when `shutdown` fires.
    async fn spawn_tls_health(
        identity: &crate::sesame::identity_store::NodeIdentity,
        shutdown: tokio_util::sync::CancellationToken,
    ) -> std::net::SocketAddr {
        use axum::{Router, routing::get};

        let config = crate::sesame::mtls::build_api_server_config(
            identity,
            crate::sesame::mtls::CrlHandle::default(),
        )
        .unwrap();
        let router = Router::new().route(
            "/v1/health",
            get(|| async { axum::Json(serde_json::json!({"status": "ok"})) }),
        );
        let router = router.route(
            "/ws",
            get(
                |headers: axum::http::HeaderMap, ws: axum::extract::WebSocketUpgrade| async move {
                    use axum::response::IntoResponse;
                    if headers
                        .get("authorization")
                        .and_then(|value| value.to_str().ok())
                        != Some("Bearer rbrg_ws")
                    {
                        return axum::http::StatusCode::UNAUTHORIZED.into_response();
                    }
                    ws.on_upgrade(|_socket| async {}).into_response()
                },
            ),
        );
        spawn_tls_router(config, router, shutdown).await
    }

    /// Serve `router` over TLS with `config` on an ephemeral port. Returns
    /// the address; the task ends when `shutdown` fires.
    async fn spawn_tls_router(
        config: Arc<rustls::ServerConfig>,
        router: axum::Router,
        shutdown: tokio_util::sync::CancellationToken,
    ) -> std::net::SocketAddr {
        use tower::Service as _;

        let acceptor = tokio_rustls::TlsAcceptor::from(config);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let mut make_service = router.into_make_service();
            loop {
                tokio::select! {
                    _ = shutdown.cancelled() => return,
                    accepted = listener.accept() => {
                        let Ok((tcp, _)) = accepted else { continue };
                        let acceptor = acceptor.clone();
                        let service = match make_service.call(()).await {
                            Ok(s) => s,
                            Err(infallible) => match infallible {},
                        };
                        tokio::spawn(async move {
                            let Ok(tls) = acceptor.accept(tcp).await else { return };
                            let svc = hyper_util::service::TowerToHyperService::new(service);
                            let _ = hyper_util::server::conn::auto::Builder::new(
                                hyper_util::rt::TokioExecutor::new(),
                            )
                            .serve_connection_with_upgrades(hyper_util::rt::TokioIo::new(tls), svc)
                            .await;
                        });
                    }
                }
            }
        });
        addr
    }

    fn test_identity(
        hierarchy: &crate::sesame::ca::CaHierarchy,
        node_id: &str,
    ) -> crate::sesame::identity_store::NodeIdentity {
        use std::time::{Duration, SystemTime};
        let (cert_der, key_der, serial) = crate::sesame::ca::issue_node_cert(
            node_id,
            crate::sesame::types::SerialNumber(1),
            &hierarchy.node.signing_keypair,
            &hierarchy.node.certificate_params,
        )
        .unwrap();
        let now = SystemTime::now();
        crate::sesame::identity_store::NodeIdentity {
            node_id: node_id.to_string(),
            certificate_der: cert_der,
            private_key_der: key_der,
            serial,
            ca_generation: 0,
            trust: crate::sesame::trust::TrustSet::single(
                hierarchy.node.ca.certificate_der.clone(),
                hierarchy.root.ca.certificate_der.clone(),
            ),
            node_ca_der: hierarchy.node.ca.certificate_der.clone(),
            root_ca_der: hierarchy.root.ca.certificate_der.clone(),
            not_before: now,
            not_after: now + Duration::from_secs(3600),
        }
    }

    #[tokio::test]
    async fn websocket_uses_the_pinned_cluster_ca_and_bearer() {
        let hierarchy = crate::sesame::ca::generate_ca_hierarchy("websocket-test", b"ikm").unwrap();
        let identity = test_identity(&hierarchy, "node-01");
        let shutdown = tokio_util::sync::CancellationToken::new();
        let address = spawn_tls_health(&identity, shutdown.clone()).await;
        let ca = pem_cert(&hierarchy.node.ca.certificate_der);
        let client =
            BunClient::new_with_ca(&format!("https://{address}"), Some("rbrg_ws"), &ca).unwrap();
        let result = client.ws_connect("/ws").await;
        shutdown.cancel();
        assert!(
            result.is_ok(),
            "pinned WebSocket connection failed: {result:?}"
        );
    }

    #[tokio::test]
    async fn replacing_bearer_preserves_explicit_ca_and_uses_the_new_credential() {
        let hierarchy = crate::sesame::ca::generate_ca_hierarchy("scoped-client", b"ikm").unwrap();
        let identity = test_identity(&hierarchy, "node-01");
        let shutdown = tokio_util::sync::CancellationToken::new();
        let address = spawn_tls_health(&identity, shutdown.clone()).await;
        let ca = pem_cert(&hierarchy.node.ca.certificate_der);
        let client =
            BunClient::new_with_ca(&format!("https://{address}"), Some("original"), &ca).unwrap();
        // This endpoint accepts only rbrg_ws. The replacement must keep the
        // explicit CA without inheriting the old credential's default header.
        let result = client.with_token("rbrg_ws").ws_connect("/ws").await;
        shutdown.cancel();
        assert!(result.is_ok(), "replacement credential failed: {result:?}");
    }

    #[tokio::test]
    async fn websocket_refuses_an_unrelated_ca() {
        let hierarchy =
            crate::sesame::ca::generate_ca_hierarchy("websocket-server", b"ikm").unwrap();
        let other = crate::sesame::ca::generate_ca_hierarchy("unrelated", b"other").unwrap();
        let identity = test_identity(&hierarchy, "node-01");
        let shutdown = tokio_util::sync::CancellationToken::new();
        let address = spawn_tls_health(&identity, shutdown.clone()).await;
        let ca = pem_cert(&other.node.ca.certificate_der);
        let client =
            BunClient::new_with_ca(&format!("https://{address}"), Some("rbrg_ws"), &ca).unwrap();
        let result = client.ws_connect("/ws").await;
        shutdown.cancel();
        assert!(result.is_err());
    }

    /// Without a cluster CA, `wss://` falls back to tokio-tungstenite's
    /// bundled public roots (`rustls-tls-webpki-roots`). A dependency bump
    /// that stopped verifying certificates would let this private-CA server
    /// through.
    #[tokio::test]
    async fn websocket_without_a_cluster_ca_refuses_a_private_certificate() {
        let hierarchy =
            crate::sesame::ca::generate_ca_hierarchy("websocket-no-ca", b"ikm").unwrap();
        let identity = test_identity(&hierarchy, "node-01");
        let shutdown = tokio_util::sync::CancellationToken::new();
        let address = spawn_tls_health(&identity, shutdown.clone()).await;
        let client = BunClient::build(&format!("https://{address}"), Some("rbrg_ws"), None);
        let result = client.ws_connect("/ws").await;
        shutdown.cancel();
        let error = format!("{:?}", result.err());
        assert!(
            error.contains("certificate"),
            "expected a certificate verification failure, got {error}"
        );
    }

    /// The legitimate mTLS path must keep working with built-in roots disabled:
    /// a client trusting the cluster CA reaches the agent over HTTPS even though
    /// the server certificate's name (`node-01`) doesn't match `127.0.0.1`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ca_cert_client_completes_https_round_trip_with_hostname_mismatch() {
        let hierarchy =
            crate::sesame::ca::generate_ca_hierarchy("client-tls-test", b"ikm").unwrap();
        let server = test_identity(&hierarchy, "node-01");
        let shutdown = tokio_util::sync::CancellationToken::new();
        let addr = spawn_tls_health(&server, shutdown.clone()).await;

        let ca_pem = pem_cert(&hierarchy.node.ca.certificate_der);
        let client = BunClient::build(&format!("https://{addr}"), None, Some(&ca_pem));
        client
            .health()
            .await
            .expect("cluster-CA client should reach the agent over HTTPS");

        let workload = client.workload_http_builder().unwrap().build().unwrap();
        assert!(
            workload
                .get(format!("https://{addr}/v1/health"))
                .send()
                .await
                .is_err(),
            "workload clients must not inherit the control-plane hostname exception"
        );

        shutdown.cancel();
    }

    async fn assert_lease_cleanup_responses(
        responses: Vec<(axum::http::Method, axum::http::StatusCode)>,
        expected_error: Option<u16>,
    ) {
        use std::collections::VecDeque;
        use std::sync::Arc;
        let remaining = Arc::new(tokio::sync::Mutex::new(VecDeque::from(responses)));
        let handler_remaining = remaining.clone();
        let router = axum::Router::new().route(
            "/v1/test/leases/fixture",
            axum::routing::any(move |method: axum::http::Method| {
                let remaining = handler_remaining.clone();
                async move {
                    let (expected, status) = remaining.lock().await.pop_front().unwrap();
                    assert_eq!(method, expected);
                    (status, "fixture response")
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let result = BunClient::new_with_token(&format!("http://{address}"), None)
            .release_test_lease("fixture")
            .await;
        server.abort();
        let _ = server.await;
        match expected_error {
            Some(expected) => assert!(
                matches!(result, Err(RelishError::ApiError { status, .. }) if status == expected),
                "{result:?}"
            ),
            None => result.unwrap(),
        }
        assert!(remaining.lock().await.is_empty());
    }

    #[tokio::test]
    async fn lease_cleanup_retries_unavailable_leaders_until_positive_confirmation() {
        use axum::http::{Method, StatusCode};
        assert_lease_cleanup_responses(
            vec![
                (Method::DELETE, StatusCode::SERVICE_UNAVAILABLE),
                (Method::DELETE, StatusCode::ACCEPTED),
                (Method::GET, StatusCode::SERVICE_UNAVAILABLE),
                (Method::GET, StatusCode::OK),
                (Method::GET, StatusCode::NOT_FOUND),
            ],
            None,
        )
        .await;
        assert_lease_cleanup_responses(
            vec![
                (Method::DELETE, StatusCode::SERVICE_UNAVAILABLE),
                (Method::DELETE, StatusCode::NO_CONTENT),
            ],
            None,
        )
        .await;
    }

    #[tokio::test]
    async fn lease_cleanup_preserves_permanent_refusals_without_retrying() {
        use axum::http::{Method, StatusCode};
        for status in [
            StatusCode::UNAUTHORIZED,
            StatusCode::FORBIDDEN,
            StatusCode::CONFLICT,
            StatusCode::NOT_FOUND,
        ] {
            assert_lease_cleanup_responses(vec![(Method::DELETE, status)], Some(status.as_u16()))
                .await;
        }
        for status in [
            StatusCode::UNAUTHORIZED,
            StatusCode::FORBIDDEN,
            StatusCode::CONFLICT,
        ] {
            assert_lease_cleanup_responses(
                vec![
                    (Method::DELETE, StatusCode::ACCEPTED),
                    (Method::GET, status),
                ],
                Some(status.as_u16()),
            )
            .await;
        }
    }

    #[tokio::test]
    async fn lease_cleanup_unavailable_leader_remains_bounded_by_the_original_deadline() {
        use std::sync::Arc;
        let entered = Arc::new(tokio::sync::Notify::new());
        let handler_entered = entered.clone();
        let router = axum::Router::new().route(
            "/v1/test/leases/fixture",
            axum::routing::delete(move || {
                let entered = handler_entered.clone();
                async move {
                    entered.notify_one();
                    axum::http::StatusCode::SERVICE_UNAVAILABLE
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let cleanup = tokio::spawn(async move {
            BunClient::new_with_token(&format!("http://{address}"), None)
                .release_test_lease("fixture")
                .await
        });
        tokio::time::timeout(std::time::Duration::from_secs(2), entered.notified())
            .await
            .unwrap();
        tokio::time::pause();
        tokio::time::advance(lease_release_budget() + std::time::Duration::from_secs(1)).await;
        let result = cleanup.await.unwrap();
        server.abort();
        let _ = server.await;
        assert!(
            matches!(result, Err(RelishError::RequestTimeout)),
            "{result:?}"
        );
    }

    /// V02 soak: an owner that was still retiring 30 s after the release made
    /// cleanup `unknown`, although the product allows a retirement longer
    /// than that. The wait now lasts as long as the product's own bound.
    #[tokio::test]
    async fn lease_cleanup_keeps_waiting_while_owners_are_within_their_retirement_bound() {
        use std::sync::Arc;
        let polled = Arc::new(tokio::sync::Notify::new());
        let handler_polled = polled.clone();
        let router = axum::Router::new().route(
            "/v1/test/leases/fixture",
            axum::routing::any(move |method: axum::http::Method| {
                let polled = handler_polled.clone();
                async move {
                    if method == axum::http::Method::DELETE {
                        return axum::http::StatusCode::ACCEPTED;
                    }
                    polled.notify_one();
                    axum::http::StatusCode::OK
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let client = BunClient::new_with_token(&format!("http://{address}"), None);
        // Driven on this task rather than spawned, so the paused clock below
        // advances only when this task has nothing else to do.
        let cleanup = client.release_test_lease("fixture");
        tokio::pin!(cleanup);
        tokio::select! {
            result = &mut cleanup => panic!("cleanup ended before its first poll: {result:?}"),
            _ = polled.notified() => {}
        }
        // A paused clock jumps to the earliest pending timer whenever the
        // runtime waits on I/O. Sleeping here makes 31 s that earliest timer,
        // so the release's own deadline can only fire first if it's shorter.
        tokio::time::pause();
        tokio::select! {
            result = &mut cleanup => panic!(
                "gave up on an owner still inside the product's retirement bound: {result:?}"
            ),
            _ = tokio::time::sleep(std::time::Duration::from_secs(31)) => {}
        }
        let result = cleanup.await;
        server.abort();
        let _ = server.await;
        assert!(
            matches!(result, Err(RelishError::RequestTimeout)),
            "{result:?}"
        );
    }

    #[test]
    fn lease_release_budget_is_the_products_retirement_bound() {
        let confirmation =
            crate::config::node::RuntimeSection::default().stop_confirmation_timeout();
        assert_eq!(
            lease_release_budget(),
            crate::cluster::orchestrate::lease_retirement_bound(confirmation)
        );
    }

    /// Whoever upgrades the cluster first runs this `relish` against nodes
    /// one release on. Their report names things this binary doesn't know;
    /// `relish` reads the rest (#3404).
    #[tokio::test]
    async fn a_newer_nodes_own_report_is_read_without_the_names_this_relish_lacks() {
        use crate::bun::capabilities::{Capability, CapabilityState};
        let node = newer_node::serve(newer_node::report_with_a_new_policy_field("node-1")).await;
        let client = BunClient::new_with_token(&node.address, None);

        let report = client.capabilities().await.unwrap();
        assert_eq!(report.node_id, "node-1");
        assert_eq!(report.version, "9.9.9");
        assert_eq!(
            report.state(Capability::Metrics),
            CapabilityState::Available
        );
        assert_eq!(
            client.capabilities_as_reported().await.unwrap().node_id,
            "node-1"
        );
    }

    /// A command that only looks uses what it can read. One about to
    /// change the cluster stops at a policy field it can't read, and at
    /// nothing else: not at a capability, an operation or an endpoint.
    #[tokio::test]
    async fn only_an_unread_policy_field_refuses_the_read_for_a_change() {
        let node = newer_node::serve(newer_node::report("node-1")).await;
        let client = BunClient::new_with_token(&node.address, None);
        let read = client.capabilities_read().await.unwrap();
        assert_eq!(
            read.unread
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>(),
            [
                "capability teleportation",
                "operation bend_time",
                "service_endpoints.dashboard",
                "test_policy.allowed_operations bend_time",
            ]
        );
        assert_eq!(read.unread_policy_fields(), Vec::<String>::new());
        assert_eq!(client.capabilities_for_change().await.unwrap(), read.report);
        // The operation this relish can name is still granted; the one it
        // can't is simply absent, which grants nothing.
        assert_eq!(
            read.report.test_policy.allowed_operations,
            [crate::testkit::safety::OperationPermission::ProvisionIsolatedWorkloads].into()
        );

        let node = newer_node::serve(newer_node::report_with_a_new_policy_field("node-1")).await;
        let client = BunClient::new_with_token(&node.address, None);
        let read = client.capabilities_read().await.unwrap();
        assert_eq!(read.unread_policy_fields(), ["test_policy.forbidden_hours"]);
        let error = client.capabilities_for_change().await.unwrap_err();
        assert!(
            matches!(&error, RelishError::UnreadTestPolicy(unread)
                if unread.node_id == "node-1" && unread.node_version == "9.9.9"),
            "{error:?}"
        );
        assert_eq!(
            error.to_string(),
            format!(
                "the test policy on node node-1 (9.9.9) has a setting this relish ({}) doesn't \
                 know: test_policy.forbidden_hours. It may forbid this run, so relish went no \
                 further; upgrade relish to 9.9.9 and run this again",
                env!("CARGO_PKG_VERSION")
            )
        );
    }

    /// The refusal counts what it names: "a setting" for one field,
    /// "settings" for several, joined with commas.
    #[test]
    fn the_refusal_says_settings_when_several_policy_fields_are_unread() {
        let unread = UnreadTestPolicy {
            node_id: "node-1".to_string(),
            node_version: "9.9.9".to_string(),
            fields: vec![
                "test_policy.forbidden_hours".to_string(),
                "test_policy.quiet_days".to_string(),
            ],
        };
        assert_eq!(
            unread.to_string(),
            format!(
                "the test policy on node node-1 (9.9.9) has settings this relish ({}) doesn't \
                 know: test_policy.forbidden_hours, test_policy.quiet_days. It may forbid this \
                 run, so relish went no further; upgrade relish to 9.9.9 and run this again",
                env!("CARGO_PKG_VERSION")
            )
        );
    }

    /// The node asked puts its own report into the cluster view unfiltered,
    /// so the view needs the same reading, entry by entry.
    #[tokio::test]
    async fn a_newer_nodes_cluster_view_is_read_without_the_names_this_relish_lacks() {
        use crate::bun::capabilities::CollectedNodeCapability;
        let node = newer_node::serve(newer_node::report_with_a_new_policy_field("node-1")).await;
        let client = BunClient::new_with_token(&node.address, None);

        let view = client.cluster_capabilities().await.unwrap();
        assert_eq!(view.nodes.len(), 3);
        let unread_of = |index: usize| match &view.nodes[index] {
            CollectedNodeCapability::Evidence { report, unread, .. } => {
                assert_eq!(report.version, "9.9.9");
                unread.clone()
            }
            other => panic!("expected evidence, got {other:?}"),
        };
        assert_eq!(
            unread_of(0),
            [
                "capability teleportation",
                "operation bend_time",
                "service_endpoints.dashboard",
                "test_policy.allowed_operations bend_time",
                "test_policy.forbidden_hours",
            ]
        );
        // What the collecting node couldn't read of its peer stays, and
        // what this relish can't read is added to it.
        assert_eq!(
            unread_of(1),
            [
                "capability warp_drive",
                "capability teleportation",
                "operation bend_time",
                "service_endpoints.dashboard",
                "test_policy.allowed_operations bend_time",
            ]
        );
        assert!(matches!(
            view.nodes[2],
            CollectedNodeCapability::Unknown { .. }
        ));
    }

    #[tokio::test]
    async fn managed_capabilities_use_only_declared_host_forwards() {
        use crate::bun::capabilities::{ClusterCapabilities, ServiceEndpoints};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let router = axum::Router::new().route(
            "/v1/capabilities",
            axum::routing::get(|| async {
                axum::Json(ClusterCapabilities {
                    service_endpoints: ServiceEndpoints {
                        registry: Some("https://192.168.104.2:5050".into()),
                        ingress_http: Some("http://0.0.0.0:80".into()),
                        ingress_https: Some("https://0.0.0.0:443".into()),
                    },
                    ..Default::default()
                })
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let forwards = ServiceEndpoints {
            registry: Some("https://127.0.0.1:15050".into()),
            ingress_http: Some("http://127.0.0.1:18080".into()),
            ingress_https: None,
        };
        let client = BunClient::new_with_token(&format!("http://{address}"), None)
            .with_service_endpoints(forwards.clone());
        assert_eq!(
            client.capabilities().await.unwrap().service_endpoints,
            forwards
        );
        assert_eq!(
            client
                .with_token("scoped")
                .capabilities()
                .await
                .unwrap()
                .service_endpoints,
            forwards
        );
        assert!(
            client
                .registry_http_client("http://192.168.104.2:5050")
                .is_err()
        );
        server.abort();
    }

    /// With built-in roots off, only the configured CA is trusted: a client
    /// handed a *different* CA must refuse the connection rather than fall back
    /// to any other trust anchor.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn client_rejects_a_server_signed_by_an_untrusted_ca() {
        let server_hierarchy =
            crate::sesame::ca::generate_ca_hierarchy("server-ca", b"ikm").unwrap();
        let other_hierarchy = crate::sesame::ca::generate_ca_hierarchy("other-ca", b"ikm").unwrap();
        let server = test_identity(&server_hierarchy, "node-01");
        let shutdown = tokio_util::sync::CancellationToken::new();
        let addr = spawn_tls_health(&server, shutdown.clone()).await;

        let wrong_ca_pem = pem_cert(&other_hierarchy.node.ca.certificate_der);
        let client = BunClient::build(&format!("https://{addr}"), None, Some(&wrong_ca_pem));
        assert!(
            client.health().await.is_err(),
            "a client trusting a different CA must refuse the connection"
        );

        shutdown.cancel();
    }

    /// The workload client merges the cluster CA with the public roots, so
    /// it's the one a changed reqwest trust default could widen. A different
    /// cluster CA must still be refused, and the right one accepted.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn workload_client_refuses_a_server_signed_by_a_different_cluster_ca() {
        let server_hierarchy =
            crate::sesame::ca::generate_ca_hierarchy("server-ca", b"ikm").unwrap();
        let other_hierarchy = crate::sesame::ca::generate_ca_hierarchy("other-ca", b"ikm").unwrap();
        let server = test_identity(&server_hierarchy, "node-01");
        let shutdown = tokio_util::sync::CancellationToken::new();
        let addr = spawn_tls_health(&server, shutdown.clone()).await;
        // The workload client verifies hostnames; the node leaf names `node-01`.
        let url = format!("https://node-01:{}/v1/health", addr.port());

        let wrong_ca_pem = pem_cert(&other_hierarchy.node.ca.certificate_der);
        let wrong = BunClient::build(&format!("https://{addr}"), None, Some(&wrong_ca_pem))
            .workload_http_builder()
            .unwrap()
            .resolve("node-01", addr)
            .build()
            .unwrap();
        let refused = wrong.get(&url).send().await;
        assert!(refused.is_err(), "{refused:?}");

        let right_ca_pem = pem_cert(&server_hierarchy.node.ca.certificate_der);
        let right = BunClient::build(&format!("https://{addr}"), None, Some(&right_ca_pem))
            .workload_http_builder()
            .unwrap()
            .resolve("node-01", addr)
            .build()
            .unwrap();
        assert!(right.get(&url).send().await.unwrap().status().is_success());

        shutdown.cancel();
    }

    /// Serve `GET /v1/health` over TLS presenting `chain` (leaf first) with
    /// `key`, recording any Authorization header that reaches it.
    async fn spawn_tls_capture(
        chain: Vec<Vec<u8>>,
        key: Vec<u8>,
        shutdown: tokio_util::sync::CancellationToken,
    ) -> (std::net::SocketAddr, Arc<Mutex<Option<String>>>) {
        use axum::{Router, http::HeaderMap, routing::get};

        let captured: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let cap = Arc::clone(&captured);
        let router = Router::new().route(
            "/v1/health",
            get(move |headers: HeaderMap| {
                let cap = Arc::clone(&cap);
                async move {
                    *cap.lock().unwrap() = headers
                        .get("authorization")
                        .and_then(|v| v.to_str().ok())
                        .map(String::from);
                    axum::Json(serde_json::json!({"status": "ok"}))
                }
            }),
        );
        let config =
            rustls::ServerConfig::builder_with_provider(Arc::new(crate::tls_provider::ring()))
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(
                    chain.into_iter().map(CertificateDer::from).collect(),
                    rustls::pki_types::PrivateKeyDer::Pkcs8(key.into()),
                )
                .unwrap();
        let addr = spawn_tls_router(Arc::new(config), router, shutdown).await;
        (addr, captured)
    }

    /// Ask the server at `addr` for its health with the root CA as the only
    /// anchor and a bearer token.
    async fn health_with_root_anchor(
        hierarchy: &crate::sesame::ca::CaHierarchy,
        addr: std::net::SocketAddr,
    ) -> Result<(), RelishError> {
        let root = pem_cert(&hierarchy.root.ca.certificate_der);
        BunClient::build(&format!("https://{addr}"), Some("rbrg_test"), Some(&root))
            .health()
            .await
    }

    /// Workload identity certificates chain to the cluster root, carry the
    /// server-auth usage, and their keys live inside the workload (#2396).
    /// The CLI must not take one for the API server, and must not send the
    /// operator's token to it. A node certificate under the same root is
    /// still accepted.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cluster_client_refuses_a_workload_certificate_under_the_same_root() {
        use crate::sesame::identity::{CertUsage, create_workload_csr, validate_and_sign_csr};
        use crate::sesame::types::{SerialNumber, SpiffeUri, WorkloadType};

        let hierarchy = crate::sesame::ca::generate_ca_hierarchy("c", b"ikm").unwrap();
        let uri = SpiffeUri {
            namespace: "default".to_string(),
            workload_type: WorkloadType::App,
            name: "web".to_string(),
            trust_domain: "c".to_string(),
        };
        let (csr, workload_key) = create_workload_csr(&uri).unwrap();
        let workload_leaf = validate_and_sign_csr(
            &csr,
            &uri,
            SerialNumber(9),
            CertUsage::Mtls,
            &hierarchy.workload.signing_keypair,
            &hierarchy.workload.certificate_params,
            std::time::SystemTime::now(),
        )
        .unwrap();
        let shutdown = tokio_util::sync::CancellationToken::new();
        let (addr, captured) = spawn_tls_capture(
            vec![workload_leaf, hierarchy.workload.ca.certificate_der.clone()],
            workload_key,
            shutdown.clone(),
        )
        .await;
        let refused = health_with_root_anchor(&hierarchy, addr).await;
        assert!(
            refused.is_err(),
            "a workload leaf was accepted: {refused:?}"
        );
        assert!(captured.lock().unwrap().is_none(), "the token reached it");

        let node = test_identity(&hierarchy, "node-01");
        let node_addr = spawn_tls_health(&node, shutdown.clone()).await;
        let accepted = health_with_root_anchor(&hierarchy, node_addr).await;
        shutdown.cancel();
        assert!(accepted.is_ok(), "a node leaf was refused: {accepted:?}");
    }

    /// Ingress certificates chain to the same root with the server-auth
    /// usage, so the CLI must refuse them as the API server too (#2396).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cluster_client_refuses_an_ingress_certificate_under_the_same_root() {
        let hierarchy = crate::sesame::ca::generate_ca_hierarchy("c", b"ikm").unwrap();
        let (chain, key) = crate::wrapper::tls::issue_ingress_cert(
            &["app.example.com".to_string()],
            std::time::Duration::from_secs(3600),
            &hierarchy.ingress.signing_keypair,
            &hierarchy.ingress.certificate_params,
            &CertificateDer::from(hierarchy.ingress.ca.certificate_der.clone()),
        )
        .unwrap();
        let key = key.secret_der().to_vec();
        let shutdown = tokio_util::sync::CancellationToken::new();
        let (addr, captured) = spawn_tls_capture(
            chain
                .into_iter()
                .map(|certificate| certificate.to_vec())
                .collect(),
            key,
            shutdown.clone(),
        )
        .await;
        let refused = health_with_root_anchor(&hierarchy, addr).await;
        shutdown.cancel();
        assert!(
            refused.is_err(),
            "an ingress leaf was accepted: {refused:?}"
        );
        assert!(captured.lock().unwrap().is_none(), "the token reached it");
    }

    /// Start a throwaway server that records the Authorization header it sees on
    /// `GET /v1/health`. Returns its base URL and the captured value.
    async fn capture_server() -> (String, Arc<Mutex<Option<String>>>) {
        use axum::{Router, http::HeaderMap, routing::get};

        let captured: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let cap = Arc::clone(&captured);
        let app = Router::new().route(
            "/v1/health",
            get(move |headers: HeaderMap| {
                let cap = Arc::clone(&cap);
                async move {
                    *cap.lock().unwrap() = headers
                        .get("authorization")
                        .and_then(|v| v.to_str().ok())
                        .map(String::from);
                    axum::Json(serde_json::json!({"status": "ok"}))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (format!("http://{addr}"), captured)
    }

    #[tokio::test]
    async fn client_attaches_bearer_header_when_token_present() {
        let (url, captured) = capture_server().await;
        let client = BunClient::new_with_token(&url, Some("rbrg_abc"));
        client.health().await.unwrap();
        assert_eq!(captured.lock().unwrap().as_deref(), Some("Bearer rbrg_abc"));
    }

    #[tokio::test]
    async fn client_sends_no_authorization_without_a_token() {
        let (url, captured) = capture_server().await;
        let client = BunClient::new_with_token(&url, None);
        client.health().await.unwrap();
        assert!(captured.lock().unwrap().is_none());
    }

    #[tokio::test]
    async fn changing_only_the_node_address_preserves_authentication() {
        let (url, captured) = capture_server().await;
        let entry = BunClient::new_with_token("http://127.0.0.1:1", Some("rbrg_cluster"));
        entry.with_base_url(&url).health().await.unwrap();
        assert_eq!(
            captured.lock().unwrap().as_deref(),
            Some("Bearer rbrg_cluster")
        );
    }

    #[test]
    fn resolve_token_prefers_flag_over_env() {
        let flag = Some("rbrg_flag".to_string());
        assert_eq!(
            pick_token(Some(&flag), Some("rbrg_env".to_string())),
            Some("rbrg_flag".to_string())
        );
        // Flag explicitly absent -> fall back to env.
        assert_eq!(
            pick_token(Some(&None), Some("rbrg_env".to_string())),
            Some("rbrg_env".to_string())
        );
        // Flag never set -> env.
        assert_eq!(
            pick_token(None, Some("rbrg_env".to_string())),
            Some("rbrg_env".to_string())
        );
        // Neither -> none.
        assert_eq!(pick_token(None, None), None);
    }

    #[test]
    fn resolve_endpoint_prefers_flag_over_env() {
        let flag = Some("https://flag.example:9117".to_string());
        assert_eq!(
            pick_endpoint(Some(&flag), Some("https://env.example:9117".to_string())),
            Some("https://flag.example:9117".to_string())
        );
        assert_eq!(
            pick_endpoint(Some(&None), Some("https://env.example:9117".to_string())),
            Some("https://env.example:9117".to_string())
        );
        assert_eq!(pick_endpoint(None, None), None);
    }

    /// #1695: an MCPB client passes an optional setting the user left blank
    /// as an empty variable. Blank must mean "not set", so the saved
    /// context's own token is used rather than an empty bearer.
    #[test]
    fn blank_token_variable_counts_as_unset() {
        for blank in ["", "   ", "\t\n"] {
            assert_eq!(pick_token(None, Some(blank.to_string())), None);
            assert_eq!(pick_token(Some(&None), Some(blank.to_string())), None);
        }
        let flag = Some("rbrg_flag".to_string());
        assert_eq!(
            pick_token(Some(&flag), Some(String::new())),
            Some("rbrg_flag".to_string())
        );
    }

    /// #1695: a blank `RELIABURGER_ENDPOINT` falls back to the current
    /// context instead of failing as an invalid URL.
    #[test]
    fn blank_endpoint_variable_counts_as_unset() {
        for blank in ["", "   ", "\t\n"] {
            assert_eq!(pick_endpoint(None, Some(blank.to_string())), None);
            assert_eq!(pick_endpoint(Some(&None), Some(blank.to_string())), None);
        }
        let flag = Some("https://flag.example:9117".to_string());
        assert_eq!(
            pick_endpoint(Some(&flag), Some(String::new())),
            Some("https://flag.example:9117".to_string())
        );
    }

    /// A firewall that drops packets makes the connection time out. Nothing
    /// was sent, so "the operation may still be running" would be wrong.
    #[tokio::test]
    async fn a_connection_that_never_opens_is_unreachable_even_when_it_times_out() {
        let client = crate::http_client::builder()
            .connect_timeout(std::time::Duration::from_millis(1))
            .build()
            .unwrap();
        // TEST-NET-1 (RFC 5737) is never routed: the connect times out or fails.
        let error = client
            .get("http://192.0.2.1:9117/v1/health")
            .send()
            .await
            .unwrap_err();
        assert!(error.is_connect(), "{error:?}");
        let RelishError::AgentUnreachable { endpoint, .. } = classify_error(error) else {
            panic!("a connection that never opened must read as unreachable");
        };
        assert_eq!(endpoint, "http://192.0.2.1:9117");
    }

    /// The error names the endpoint relish actually dialled, not the
    /// localhost:9117 default, and says the port refused the connection.
    #[tokio::test]
    async fn a_refused_connection_names_the_endpoint_and_says_refused() {
        let address = crate::refused_address::refused_address();
        let client = BunClient::build(&format!("http://{address}"), None, None);

        let error = client.health().await.unwrap_err();

        let RelishError::AgentUnreachable { endpoint, cause } = &error else {
            panic!("expected unreachable, got {error:?}");
        };
        assert_eq!(endpoint, &format!("http://{address}"));
        assert_eq!(cause, &crate::relish::UnreachableCause::Refused);
        let message = error.to_string();
        assert!(!message.contains("localhost:9117"), "{message}");
        assert!(message.contains("connection refused"), "{message}");
    }

    /// A host name that doesn't resolve is a typo in the address, not a
    /// stopped agent.
    #[tokio::test]
    async fn a_name_that_does_not_resolve_says_so() {
        // `.invalid` is reserved (RFC 6761): it never resolves.
        let client = BunClient::build("https://no-such-node.invalid:9117", None, None);

        let error = client.health().await.unwrap_err();

        let RelishError::AgentUnreachable { endpoint, cause } = &error else {
            panic!("expected unreachable, got {error:?}");
        };
        assert_eq!(endpoint, "https://no-such-node.invalid:9117");
        assert_eq!(cause, &crate::relish::UnreachableCause::NameResolution);
        assert!(error.to_string().contains("doesn't resolve"), "{error}");
    }

    /// The commonest remote mistake: an https endpoint and no `--ca-cert`.
    /// The agent is up and listening; the fix is the CA, not restarting it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_certificate_relish_does_not_trust_names_tls_and_the_ca_flag() {
        let hierarchy =
            crate::sesame::ca::generate_ca_hierarchy("unreachable-tls", b"ikm").unwrap();
        let server = test_identity(&hierarchy, "node-01");
        let shutdown = tokio_util::sync::CancellationToken::new();
        let address = spawn_tls_health(&server, shutdown.clone()).await;
        let client = BunClient::build(&format!("https://{address}"), None, None);

        let error = client.health().await.unwrap_err();
        shutdown.cancel();

        let RelishError::AgentUnreachable { endpoint, cause } = &error else {
            panic!("expected unreachable, got {error:?}");
        };
        assert_eq!(endpoint, &format!("https://{address}"));
        assert!(
            matches!(
                cause,
                crate::relish::UnreachableCause::UntrustedCertificate(_)
            ),
            "{cause:?}"
        );
        assert!(error.to_string().contains("--ca-cert"), "{error}");
    }

    /// An agent reading the `relish.agent/v2` envelope sees `dns`, not
    /// `unreachable`, when the endpoint's name doesn't resolve, and the
    /// endpoint relish dialled.
    #[tokio::test]
    async fn an_unresolvable_name_gives_the_agent_the_dns_code() {
        use crate::relish::agent::envelope::{AgentError, ErrorCode};
        // `.invalid` is reserved (RFC 6761): it never resolves.
        let client = BunClient::build("https://no-such-node.invalid:9117", None, None);

        let error = client.health().await.unwrap_err();
        let agent_error = AgentError::from(&error);

        assert_eq!(agent_error.code, ErrorCode::Dns, "{error}");
        assert_eq!(agent_error.code.exit_status().code(), 3);
        assert_eq!(
            agent_error.endpoint.as_deref(),
            Some("https://no-such-node.invalid:9117")
        );
    }

    /// A server whose certificate chains to a CA relish wasn't given reads as
    /// `tls_untrusted`: the agent is up, and the fix is `--ca-cert`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_untrusted_certificate_gives_the_agent_the_tls_untrusted_code() {
        use crate::relish::agent::envelope::{AgentError, ErrorCode};
        let hierarchy =
            crate::sesame::ca::generate_ca_hierarchy("untrusted-agent", b"ikm").unwrap();
        let server = test_identity(&hierarchy, "node-01");
        let shutdown = tokio_util::sync::CancellationToken::new();
        let address = spawn_tls_health(&server, shutdown.clone()).await;
        let client = BunClient::build(&format!("https://{address}"), None, None);

        let error = client.health().await.unwrap_err();
        shutdown.cancel();
        let agent_error = AgentError::from(&error);

        assert_eq!(agent_error.code, ErrorCode::TlsUntrusted, "{error}");
        assert_eq!(agent_error.code.exit_status().code(), 3);
        assert_eq!(
            agent_error.endpoint.as_deref(),
            Some(format!("https://{address}").as_str())
        );
        assert!(
            agent_error
                .hint
                .as_deref()
                .unwrap_or("")
                .contains("--ca-cert"),
            "{agent_error:?}"
        );
    }

    /// Every cause says what to do; none falls back to "is it running?".
    #[test]
    fn each_unreachable_cause_names_its_fix() {
        use crate::relish::UnreachableCause;
        let message = |cause| {
            RelishError::AgentUnreachable {
                endpoint: "https://10.0.0.5:9117".to_string(),
                cause,
            }
            .to_string()
        };
        assert_eq!(
            message(UnreachableCause::NameResolution),
            "cannot reach the bun agent at https://10.0.0.5:9117: the host name doesn't resolve; check the address in --endpoint, RELIABURGER_ENDPOINT or the current context"
        );
        assert_eq!(
            message(UnreachableCause::Refused),
            "cannot reach the bun agent at https://10.0.0.5:9117: connection refused; check that bun runs there and listens on that port"
        );
        assert_eq!(
            message(UnreachableCause::UntrustedCertificate(
                "invalid peer certificate: UnknownIssuer".to_string()
            )),
            "cannot reach the bun agent at https://10.0.0.5:9117: the server's certificate isn't trusted (invalid peer certificate: UnknownIssuer); pass the cluster CA with --ca-cert or RELIABURGER_CA_CERT"
        );
        assert_eq!(
            message(UnreachableCause::Tls(
                "received corrupt message".to_string()
            )),
            "cannot reach the bun agent at https://10.0.0.5:9117: TLS handshake failed (received corrupt message); check the endpoint is https and serves TLS"
        );
        assert_eq!(
            message(UnreachableCause::TimedOut),
            "cannot reach the bun agent at https://10.0.0.5:9117: no answer before the connect timeout; the host may be down, or a firewall may drop packets to that port"
        );
    }

    #[tokio::test]
    async fn capacity_refusal_uses_the_code_not_human_wording() {
        let router = axum::Router::new().route("/v1/apply", axum::routing::post(|| async {
            (axum::http::StatusCode::UNPROCESSABLE_ENTITY, axum::Json(serde_json::json!({
                "error": {"code": "no_eligible_nodes", "app_id": {"name": "capacity-0", "namespace": "rbtest-capacity"}}
            })))
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = BunClient::new(&format!("http://{}", listener.local_addr().unwrap()));
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let config = Config::parse(
            "[app.capacity-0]\nimage = \"busybox\"\nnamespace = \"rbtest-capacity\"\n",
        )
        .unwrap();
        let error = client
            .apply_capacity_with_lease(&config, "lease-capacity")
            .await
            .unwrap_err();
        server.abort();
        assert!(matches!(error, RelishError::SchedulingRejected(
            crate::meat::scheduler::ScheduleError::NoEligibleNodes { app_id }
        ) if app_id == crate::meat::AppId::new("capacity-0", "rbtest-capacity")));
    }

    #[tokio::test]
    async fn malformed_capacity_refusals_remain_api_failures() {
        for payload in [
            serde_json::json!({"error":"no eligible nodes"}),
            serde_json::json!({"error":{"code":"no_eligible_nodes"}}),
            serde_json::json!({"error":{"code":"mystery", "app_id":{"name":"a", "namespace":"default"}}}),
        ] {
            let router = axum::Router::new().route(
                "/v1/apply",
                axum::routing::post(move || {
                    let payload = payload.clone();
                    async move {
                        (
                            axum::http::StatusCode::UNPROCESSABLE_ENTITY,
                            axum::Json(payload),
                        )
                    }
                }),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let client = BunClient::new(&format!("http://{}", listener.local_addr().unwrap()));
            let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
            let config = Config::parse("[app.a]\nimage = \"busybox\"\n").unwrap();
            let result = client
                .apply_capacity_with_lease(&config, "lease-capacity")
                .await;
            server.abort();
            assert!(matches!(
                result,
                Err(RelishError::ApiError { status: 422, .. })
            ));
        }
    }

    #[tokio::test]
    async fn alerts_refuse_missing_malformed_or_unknown_status_evidence() {
        for payload in [
            serde_json::json!({}),
            serde_json::json!({"alerts": null}),
            serde_json::json!({"alerts": {}}),
            serde_json::json!({"alerts": [{}]}),
            serde_json::json!({"alerts": [{"rule_name":"cpu", "state":"mystery", "severity":"Critical", "description":"hot", "since":1}]}),
            serde_json::json!({"alerts": [{"rule_name":"cpu", "state":"firing", "description":"hot", "since":1}]}),
        ] {
            let body = payload.clone();
            let app = axum::Router::new().route(
                "/v1/alerts",
                axum::routing::get(move || {
                    let body = body.clone();
                    async move { axum::Json(body) }
                }),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let client = BunClient::new(&format!("http://{}", listener.local_addr().unwrap()));
            let server = tokio::spawn(async move {
                axum::serve(listener, app).await.unwrap();
            });
            let result = client.alerts().await;
            server.abort();
            assert!(
                result.is_err(),
                "accepted invalid alert evidence: {payload}"
            );
        }
    }

    #[tokio::test]
    async fn alerts_preserve_empty_inventory_and_labelled_firing_status() {
        use crate::mayo::alert::{AlertPhase, AlertSeverity};

        for payload in [
            serde_json::json!({"alerts": []}),
            serde_json::json!({"alerts": [{
                "rule_name": "cpu", "state": "firing", "severity": "Critical",
                "description": "hot", "since": 42, "labels": {"app": "web"}
            }]}),
        ] {
            let body = payload.clone();
            let app = axum::Router::new().route(
                "/v1/alerts",
                axum::routing::get(move || {
                    let body = body.clone();
                    async move { axum::Json(body) }
                }),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let client = BunClient::new(&format!("http://{}", listener.local_addr().unwrap()));
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let alerts = client.alerts().await.unwrap();
            server.abort();
            assert_eq!(serde_json::to_value(&alerts).unwrap(), payload["alerts"]);
            if let Some(alert) = alerts.first() {
                assert_eq!(alert.state, AlertPhase::Firing);
                assert_eq!(alert.severity, AlertSeverity::Critical);
                assert_eq!(alert.labels["app"], "web");
                assert_eq!(alert.since, Some(42));
            }
        }
    }

    #[test]
    fn endpoint_validation_allows_loopback_http_and_requires_remote_https() {
        assert!(validate_endpoint("http://127.0.0.1:9117").is_ok());
        assert!(validate_endpoint("http://[::1]:9117").is_ok());
        assert!(validate_endpoint("http://localhost:9117").is_err());
        assert!(validate_endpoint("https://node-01.example:9117").is_ok());
        assert!(validate_endpoint("http://node-01.example:9117").is_err());
        assert!(validate_endpoint("ftp://node-01.example:9117").is_err());
        assert!(validate_endpoint("https://user:secret@node-01.example:9117").is_err());
    }
}
