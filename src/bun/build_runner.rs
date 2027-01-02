//! Asynchronous image builds (Phase 12, F2).
//!
//! The Stage 4 build handler worked but ran synchronously — a
//! minutes-long `buildah` build held the HTTP request open, and the
//! CLI's 300-second client timeout made anything real strand mid-
//! response. This module lifts that handler body into a spawned
//! runner behind a small tracker: `POST /v1/build` answers `202` with
//! a build id immediately, `GET /v1/build/{id}` reports progress, and
//! nodes without `buildah` delegate to a peer that says it has it when
//! asked for its capabilities.
//!
//! Since 12b.2 (JOB4/JOB7/D18) the tracker is Raft-durable when a
//! council exists: ids come from a replicated counter (never reused
//! across restarts), state transitions are Raft entries, delegation
//! transfers the context blob to the builder and retries across
//! capable peers, and — when the trust policy requires signatures — a
//! build only counts as `Completed` once the pushed digest carries a
//! signature that chains to the cluster CA.

use std::collections::HashMap;

use axum::Json;
use axum::extract::{Path as AxumPath, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};

use crate::meat::batch_ids::epoch_now_secs;

use super::api::ApiState;
use super::api::build_platforms::{PlatformChoice, ask_nodes, platforms_for};
use super::capabilities::{BUILDAH_PROBE_TIMEOUT, CAPABILITY_TTL_MILLIS};

/// How long a terminal build record is kept before registration-time
/// pruning removes it.
pub const TERMINAL_BUILD_RETENTION_SECS: u64 = 3600;

/// Ceiling on retained terminal build records (the deploy-history
/// cap-at-50 precedent).
pub const MAX_TERMINAL_BUILDS: usize = 50;

/// How long a build may say `Running` before it's taken as lost (#2376): a
/// runner node that never came back, or a final state that never reached
/// Raft. A day is far beyond any build's Buildah stages at the default
/// `[images] build_timeout_secs` (15 minutes each). It's a constant, not
/// derived from that per-node setting, so every Raft replica fails the
/// same records.
pub const RUNNING_BUILD_DEADLINE_SECS: u64 = 24 * 3600;

/// How long `update_build_state` keeps trying to write a build's final
/// state to Raft: long enough to ride out a leader election.
const FINAL_STATE_PATIENCE: std::time::Duration = std::time::Duration::from_secs(300);

/// How long a build request waits for this node's own Buildah to answer.
///
/// Far longer than the capability report's [`BUILDAH_PROBE_TIMEOUT`], which
/// has to fit inside a five-second collection. Only someone who asked for a
/// build waits this long, and the first `buildah --version` on a busy node
/// with a cold disk has taken over three seconds.
pub const BUILD_REQUEST_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

/// How this node runs image builds.
#[derive(Debug, Clone)]
pub struct BuildSettings {
    /// `[images] build_timeout_secs`: ceiling per Buildah stage.
    pub timeout_secs: u64,
    /// The node's own Buildah storage (`<storage.data>/buildah`).
    pub storage: crate::pickle::build::BuildahStorage,
    /// `[images] build_cache_max_bytes`: how much Buildah storage may stay
    /// behind after a build's own images are removed.
    pub cache_max_bytes: u64,
    /// How a build request asks whether this node's Buildah is there.
    pub probe: BuildahProbe,
}

/// The program that answers for Buildah, and how long a build request waits
/// for it. Tests name a script and a short wait.
#[derive(Debug, Clone)]
pub struct BuildahProbe {
    /// Run as `<program> --version`.
    pub program: std::path::PathBuf,
    /// How long it has to answer.
    pub deadline: std::time::Duration,
}

impl Default for BuildahProbe {
    fn default() -> Self {
        Self {
            program: "buildah".into(),
            deadline: BUILD_REQUEST_PROBE_TIMEOUT,
        }
    }
}

impl BuildSettings {
    /// Settings with Buildah's storage under `storage_base`.
    pub fn new(timeout_secs: u64, storage_base: &std::path::Path, cache_max_bytes: u64) -> Self {
        Self {
            timeout_secs,
            storage: crate::pickle::build::BuildahStorage::under(storage_base),
            cache_max_bytes,
            probe: BuildahProbe::default(),
        }
    }

    /// Settings for a router that never runs a build (tests, the plain
    /// `router`): the default cache cap, storage under the temp directory.
    pub fn with_timeout(timeout_secs: u64) -> Self {
        Self::new(
            timeout_secs,
            &std::env::temp_dir().join("reliaburger-buildah"),
            crate::config::node::ImagesSection::default().build_cache_max_bytes,
        )
    }
}

/// Request body for `/v1/build` and `/v1/build/run`.
///
/// `deny_unknown_fields` (JOB2): the registry destination is now
/// server-owned — a caller that smuggles a `registry_port` (or any
/// other unexpected field) to point a privileged Bun at an arbitrary
/// localhost service gets a 400, not a silently-ignored field.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BuildSubmitRequest {
    pub name: String,
    pub context_digest: String,
    pub spec: crate::config::build::BuildSpec,
}

/// Answer to `/v1/build` and `/v1/build/run`: the build was accepted.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BuildAccepted {
    /// The id to poll with `GET /v1/build/{id}`.
    pub build_id: u64,
    /// The platforms it builds for, and why those (#3376).
    #[serde(flatten)]
    pub platforms: PlatformChoice,
}

/// Lifecycle of one tracked build.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case", tag = "status")]
pub enum BuildState {
    /// The runner is fetching context / building / pushing.
    Running,
    /// Built, pushed, and (when the policy requires it) signed.
    Completed { image: String },
    /// Any stage failed; the reason is the end of what it printed.
    Failed { reason: String },
    /// Delegated to a peer builder; status reads proxy through.
    Delegated { url: String, remote_id: u64 },
}

impl BuildState {
    /// Short name of the state, for transition error messages.
    pub fn kind(&self) -> &'static str {
        match self {
            BuildState::Running => "running",
            BuildState::Completed { .. } => "completed",
            BuildState::Failed { .. } => "failed",
            BuildState::Delegated { .. } => "delegated",
        }
    }

    /// Whether the state can never change again on this node.
    /// `Delegated` counts: the entry node's record is a pointer, and
    /// the real lifecycle lives on the builder.
    pub fn is_terminal(&self) -> bool {
        !matches!(self, BuildState::Running)
    }
}

/// One tracked build: what it builds, where it runs, and its state.
/// Serialised into the Raft state machine, so every field is data.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildRecord {
    /// The `[build.*]` section name.
    pub name: String,
    /// Gossip name of the node running the build; `None` for records
    /// created before the runner was known (delegated pointers).
    pub runner_node: Option<String>,
    /// Current lifecycle state.
    pub state: BuildState,
    /// Registration time as seconds since the Unix epoch.
    pub created_at_epoch_secs: u64,
    /// The destination repository (`<namespace>/<app>`) the build pushes to.
    /// `GET /v1/build/{id}` holds a scoped caller to it, so a tenant can't
    /// read another tenant's build.
    #[serde(default)]
    pub repository: Option<String>,
}

impl BuildRecord {
    /// The record's state as of `now_epoch_secs`: a `Running` build past
    /// [`RUNNING_BUILD_DEADLINE_SECS`] is `Failed`, since its runner never
    /// reported a result.
    pub fn state_at(&self, now_epoch_secs: u64) -> BuildState {
        let age = now_epoch_secs.saturating_sub(self.created_at_epoch_secs);
        if self.state == BuildState::Running && age > RUNNING_BUILD_DEADLINE_SECS {
            BuildState::Failed {
                reason: format!(
                    "the builder never reported a result within {} hours; \
                     a result arriving later is refused",
                    RUNNING_BUILD_DEADLINE_SECS / 3600
                ),
            }
        } else {
            self.state.clone()
        }
    }
}

/// Why a build state update was rejected.
#[derive(Debug, Clone, thiserror::Error, PartialEq, Eq)]
pub enum BuildUpdateError {
    #[error("build {build_id} is not tracked")]
    UnknownBuild { build_id: u64 },
    #[error("illegal build transition from {from} to {to}")]
    IllegalTransition {
        from: &'static str,
        to: &'static str,
    },
}

/// The durable half of build tracking, mirrored into the Raft
/// `DesiredState` when a council exists (`#[serde(default)]` there, so
/// pre-12b.2 snapshots load cleanly).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BuildDurableState {
    /// Next build id to allocate. Monotonic; never reset or reused.
    pub next_build_id: u64,
    /// Tracked builds as `(id, record)` pairs, oldest first.
    pub builds: Vec<(u64, BuildRecord)>,
}

impl Default for BuildDurableState {
    fn default() -> Self {
        Self {
            next_build_id: 1,
            builds: Vec::new(),
        }
    }
}

impl BuildDurableState {
    /// Register a build: allocate the next id, fail builds past their
    /// deadline, prune stale terminal records (using the new record's clock,
    /// so every Raft replica does the same), and store the record.
    pub fn register(&mut self, record: BuildRecord) -> u64 {
        let id = self.next_build_id.max(1);
        self.next_build_id = id + 1;
        self.expire_and_prune(record.created_at_epoch_secs);
        self.builds.push((id, record));
        id
    }

    fn expire_and_prune(&mut self, now_epoch_secs: u64) {
        for (_, record) in &mut self.builds {
            record.state = record.state_at(now_epoch_secs);
        }
        self.builds.retain(|(_, record)| {
            !(record.state.is_terminal()
                && now_epoch_secs.saturating_sub(record.created_at_epoch_secs)
                    > TERMINAL_BUILD_RETENTION_SECS)
        });
        let terminal = self
            .builds
            .iter()
            .filter(|(_, r)| r.state.is_terminal())
            .count();
        if terminal > MAX_TERMINAL_BUILDS {
            let mut to_drop = terminal - MAX_TERMINAL_BUILDS;
            self.builds.retain(|(_, record)| {
                if to_drop > 0 && record.state.is_terminal() {
                    to_drop -= 1;
                    false
                } else {
                    true
                }
            });
        }
    }

    /// Look up a build by id.
    pub fn get(&self, build_id: u64) -> Option<&BuildRecord> {
        self.builds
            .iter()
            .find(|(id, _)| *id == build_id)
            .map(|(_, record)| record)
    }

    /// Apply a state transition, validating it. A repeat of the current
    /// state kind is idempotent; anything else from a terminal state is
    /// rejected, as is any transition of a `Delegated` pointer.
    pub fn update(&mut self, build_id: u64, state: BuildState) -> Result<(), BuildUpdateError> {
        let record = self
            .builds
            .iter_mut()
            .find(|(id, _)| *id == build_id)
            .map(|(_, record)| record)
            .ok_or(BuildUpdateError::UnknownBuild { build_id })?;
        if record.state.kind() == state.kind() {
            return Ok(()); // idempotent duplicate
        }
        if record.state.is_terminal() {
            return Err(BuildUpdateError::IllegalTransition {
                from: record.state.kind(),
                to: state.kind(),
            });
        }
        record.state = state;
        Ok(())
    }
}

/// Node-local build registry. Standalone it is the only tracker; in a
/// cluster it mirrors the Raft records this node cares about, so
/// status reads don't wait on replication.
#[derive(Debug, Default)]
pub struct BuildRegistry {
    next_id: u64,
    builds: HashMap<u64, BuildRecord>,
}

impl BuildRegistry {
    /// Standalone registration with a process-local id.
    pub fn register(&mut self, record: BuildRecord) -> u64 {
        self.next_id += 1;
        self.builds.insert(self.next_id, record);
        self.next_id
    }

    /// Insert or overwrite a record under a known (Raft-allocated) id.
    pub fn set(&mut self, id: u64, record: BuildRecord) {
        self.builds.insert(id, record);
    }

    /// Update the state of a tracked record; a no-op for unknown ids.
    pub fn set_state(&mut self, id: u64, state: BuildState) {
        if let Some(record) = self.builds.get_mut(&id) {
            record.state = state;
        }
    }

    pub fn get(&self, id: u64) -> Option<BuildRecord> {
        self.builds.get(&id).cloned()
    }
}

// ---------------------------------------------------------------------------
// Durable tracking plumbing
// ---------------------------------------------------------------------------

/// Cross-node build tracking request, POSTed to the leader's
/// `/v1/build/track` by nodes whose council handle is a follower.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum BuildTrackRequest {
    /// Allocate an id and store the record; the reply carries `build_id`.
    Register { record: BuildRecord },
    /// Apply a state transition to a tracked build.
    Update { build_id: u64, state: BuildState },
}

/// Propose a tracking operation to Raft from this node, forwarding to
/// the leader over HTTP when this node's council handle is a follower.
/// Returns the allocated id for `Register`, `None` for `Update`.
async fn propose_track(
    state: &ApiState,
    request: &BuildTrackRequest,
) -> Result<Option<u64>, String> {
    let Some(council) = &state.council else {
        return Err("no council available".to_string());
    };
    let raft_request = match request {
        BuildTrackRequest::Register { record } => {
            crate::council::types::RaftRequest::BuildRegister {
                build: record.clone(),
            }
        }
        BuildTrackRequest::Update { build_id, state } => {
            crate::council::types::RaftRequest::BuildUpdate {
                build_id: *build_id,
                state: state.clone(),
            }
        }
    };
    match council.write(raft_request).await {
        Ok(crate::council::types::CouncilResponse::BuildRegistered { build_id }) => {
            Ok(Some(build_id))
        }
        Ok(crate::council::types::CouncilResponse::Refused { reason }) => Err(reason),
        Ok(_) => Ok(None),
        Err(crate::council::CouncilError::ForwardToLeader { .. }) => {
            forward_track_to_leader(state, council, request).await
        }
        Err(e) => Err(format!("raft write failed: {e}")),
    }
}

/// POST the tracking operation to the leader's `/v1/build/track`.
async fn forward_track_to_leader(
    state: &ApiState,
    council: &crate::council::CouncilNode,
    request: &BuildTrackRequest,
) -> Result<Option<u64>, String> {
    // The runner starts this request itself: nothing forwarded it here.
    let leader_url = super::api::leader_api_url(state, council, &axum::http::HeaderMap::new())
        .await
        .map_err(|refusal| match refusal {
            super::api::NoLeaderRoute::Unknown => "no cluster leader known yet".to_string(),
            other => other.to_string(),
        })?;
    let mut proxied = super::api::mark_leader_forwarded(
        state
            .cluster_http
            .client()
            .post(format!("{leader_url}/v1/build/track"))
            .json(request),
    );
    if let Some(token) = &state.service_token {
        proxied = proxied.bearer_auth(token);
    }
    let exchange = async {
        let response = proxied
            .send()
            .await
            .map_err(|e| format!("leader forward failed: {e}"))?;
        if !response.status().is_success() {
            let status = response.status();
            let body = response.text().await.unwrap_or_default();
            return Err(format!("leader refused the tracking op ({status}): {body}"));
        }
        let value: serde_json::Value = response
            .json()
            .await
            .map_err(|e| format!("leader track response unreadable: {e}"))?;
        Ok(value["build_id"].as_u64())
    };
    let deadline = super::batch::LEADER_FORWARD_TIMEOUT;
    tokio::time::timeout(deadline, exchange)
        .await
        .map_err(|_| {
            format!(
                "the leader didn't answer the tracking op within {}s",
                deadline.as_secs()
            )
        })?
}

// ---------------------------------------------------------------------------
// Signing on the leader
// ---------------------------------------------------------------------------

/// Ask the leader to sign the manifests a build pushed, POSTed to
/// `/v1/build/sign` (#331).
///
/// Only the leader can sign: provisioning the build signer reads the CA
/// through a linearised read, and the signature lands through a Raft write.
/// A build runs on whichever node has Buildah, so a follower's runner sends
/// this to the leader.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BuildSignRequest {
    /// The tracked build that pushed the manifests. It must still be
    /// running: a signature is only ever minted for a build in flight.
    pub build_id: u64,
    /// The build's namespace, which names its signing identity.
    pub namespace: String,
    /// Manifest digests to sign, as the registry catalogued them.
    pub digests: Vec<String>,
}

/// Why the leader didn't sign a build's manifests.
#[derive(Debug, thiserror::Error)]
enum BuildSignError {
    #[error("this node is not the council leader")]
    NotLeader,
    #[error("build {build_id} is not a running build")]
    NotRunning { build_id: u64 },
    #[error("{0}")]
    Refused(String),
    #[error("{0}")]
    Failed(String),
}

impl BuildSignError {
    fn status(&self) -> StatusCode {
        match self {
            BuildSignError::NotLeader | BuildSignError::Failed(_) => {
                StatusCode::SERVICE_UNAVAILABLE
            }
            BuildSignError::NotRunning { .. } | BuildSignError::Refused(_) => StatusCode::CONFLICT,
        }
    }
}

/// Marks a sign request a follower already forwarded, so a node that
/// isn't the leader either refuses it instead of forwarding it again.
const FORWARDED_SIGN_HEADER: &str = "x-reliaburger-forwarded-sign";

/// Sign every digest in `request` on this node, which must lead.
async fn sign_on_leader(
    state: &ApiState,
    request: &BuildSignRequest,
) -> Result<(), BuildSignError> {
    let Some(council) = &state.council else {
        return Err(BuildSignError::Failed("no council available".to_string()));
    };
    if !crate::bun::leadership::leads(council).await {
        return Err(BuildSignError::NotLeader);
    }
    let running = council
        .desired_state()
        .await
        .build_state
        .get(request.build_id)
        .is_some_and(|record| matches!(record.state, BuildState::Running));
    if !running {
        return Err(BuildSignError::NotRunning {
            build_id: request.build_id,
        });
    }
    let digests = request
        .digests
        .iter()
        .map(|digest| {
            crate::pickle::types::Digest::new(digest).map_err(|e| {
                BuildSignError::Refused(format!("manifest digest {digest:?} is invalid: {e}"))
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    let node_name = state.node_name.as_deref().unwrap_or("local");
    let signer = get_or_provision_build_signer(
        state.build_signers.as_ref(),
        council,
        &state.trust_domain,
        &request.namespace,
        node_name,
    )
    .await
    .map_err(BuildSignError::Failed)?;
    for digest in &digests {
        sign_pushed_image(council, &signer, digest)
            .await
            .map_err(BuildSignError::Refused)?;
    }
    Ok(())
}

/// POST `request` to the leader's `/v1/build/sign`. `inbound` is the sign
/// request this node received, or an empty map when its own runner asks.
///
/// A failure carries the status to answer: 503 when there's no leader to
/// send it to (none known, or only this node, which can't confirm it
/// leads), 502 when the leader didn't sign.
async fn forward_sign_to_leader(
    state: &ApiState,
    request: &BuildSignRequest,
    inbound: &axum::http::HeaderMap,
) -> Result<(), (StatusCode, String)> {
    let Some(council) = &state.council else {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            "no council available for signing".to_string(),
        ));
    };
    let leader_url = super::api::leader_api_url(state, council, inbound)
        .await
        .map_err(|refusal| {
            let reason = match refusal {
                super::api::NoLeaderRoute::Unknown => "no cluster leader known yet".to_string(),
                other => other.to_string(),
            };
            (StatusCode::SERVICE_UNAVAILABLE, reason)
        })?;
    let mut forwarded = super::api::mark_leader_forwarded(
        state
            .cluster_http
            .client()
            .post(format!("{leader_url}/v1/build/sign"))
            .header(FORWARDED_SIGN_HEADER, "1")
            .json(request),
    );
    if let Some(token) = &state.service_token {
        forwarded = forwarded.bearer_auth(token);
    }
    let bad_gateway = |reason: String| (StatusCode::BAD_GATEWAY, reason);
    let response = tokio::time::timeout(std::time::Duration::from_secs(30), forwarded.send())
        .await
        .map_err(|_| bad_gateway("the leader didn't answer the sign request in 30s".to_string()))?
        .map_err(|e| bad_gateway(format!("leader forward failed: {e}")))?;
    if response.status().is_success() {
        return Ok(());
    }
    let status = response.status();
    let body = response.text().await.unwrap_or_default();
    Err(bad_gateway(format!(
        "the leader refused to sign ({status}): {body}"
    )))
}

/// Have the manifests a build pushed signed: here when this node leads,
/// by the leader otherwise.
async fn request_build_signatures(
    state: &ApiState,
    request: &BuildSignRequest,
) -> Result<(), String> {
    match sign_on_leader(state, request).await {
        Err(BuildSignError::NotLeader) => {
            // The runner asks itself: nothing forwarded this request here.
            forward_sign_to_leader(state, request, &axum::http::HeaderMap::new())
                .await
                .map_err(|(_, reason)| reason)
        }
        other => other.map_err(|e| e.to_string()),
    }
}

/// `POST /v1/build/sign` — sign what a running build pushed (#331).
///
/// Node-to-node only (the system principal). The leader signs; a follower
/// forwards once to the leader, and a request that was already forwarded
/// is refused rather than passed on again.
pub async fn build_sign_handler(
    State(state): State<ApiState>,
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    headers: axum::http::HeaderMap,
    Json(request): Json<BuildSignRequest>,
) -> Response {
    if let Err(resp) = crate::sesame::auth::require_system(auth.as_deref()) {
        return resp;
    }
    let outcome = match sign_on_leader(&state, &request).await {
        Err(BuildSignError::NotLeader) if !headers.contains_key(FORWARDED_SIGN_HEADER) => {
            forward_sign_to_leader(&state, &request, &headers).await
        }
        other => other.map_err(|e| (e.status(), e.to_string())),
    };
    match outcome {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err((status, reason)) => {
            (status, Json(serde_json::json!({ "error": reason }))).into_response()
        }
    }
}

/// Register a build record durably (Raft when a council exists, the
/// local registry standalone), mirroring it locally either way.
pub(crate) async fn register_build_record(
    state: &ApiState,
    record: BuildRecord,
) -> Result<u64, String> {
    let build_id = match &state.council {
        Some(_) => propose_track(
            state,
            &BuildTrackRequest::Register {
                record: record.clone(),
            },
        )
        .await?
        .ok_or_else(|| "raft register returned no build id".to_string())?,
        None => state.build_registry.lock().await.register(record.clone()),
    };
    if state.council.is_some() {
        state.build_registry.lock().await.set(build_id, record);
    }
    Ok(build_id)
}

/// Record a build state transition durably, mirroring it locally.
/// Never fails the caller: the mirror always updates, and a Raft write is
/// tried three times, then logged (a status read fails a record its
/// runner left `Running`, and so does its deadline).
pub(crate) async fn update_build_state(state: &ApiState, build_id: u64, new_state: BuildState) {
    write_build_state(state, build_id, new_state, std::time::Duration::ZERO).await;
}

/// Record the state a build finished in. Like [`update_build_state`], but
/// the Raft write is retried for [`FINAL_STATE_PATIENCE`]: the outcome is
/// known and the write idempotent, and three tries in under a second used
/// to lose it to a leader election, leaving the replicated record `Running`
/// on every node but the runner (#2376).
async fn finish_build_state(state: &ApiState, build_id: u64, new_state: BuildState) {
    write_build_state(state, build_id, new_state, FINAL_STATE_PATIENCE).await;
}

async fn write_build_state(
    state: &ApiState,
    build_id: u64,
    new_state: BuildState,
    patience: std::time::Duration,
) {
    state
        .build_registry
        .lock()
        .await
        .set_state(build_id, new_state.clone());
    if state.council.is_none() {
        return;
    }
    let request = BuildTrackRequest::Update {
        build_id,
        state: new_state,
    };
    let started = tokio::time::Instant::now();
    let mut pause = std::time::Duration::from_millis(200);
    for attempt in 1u32.. {
        let error = match propose_track(state, &request).await {
            Ok(_) => return,
            Err(error) => error,
        };
        if attempt >= 3 && started.elapsed() + pause > patience {
            crate::diag!("bun: build {build_id}: state update not written to raft: {error}");
            return;
        }
        tokio::time::sleep(pause).await;
        pause = (pause * 2).min(std::time::Duration::from_secs(10));
    }
}

/// Look up a build record: the local mirror first, then the replicated
/// Raft state (which also serves reads for builds registered elsewhere).
async fn lookup_build(state: &ApiState, build_id: u64) -> Option<BuildRecord> {
    if let Some(record) = state.build_registry.lock().await.get(build_id) {
        return Some(record);
    }
    let council = state.council.as_ref()?;
    council
        .desired_state()
        .await
        .build_state
        .get(build_id)
        .cloned()
}

// ---------------------------------------------------------------------------
// Filesystem and subprocess plumbing
// ---------------------------------------------------------------------------

/// An owned build directory that deletes itself on drop (JOB6).
///
/// Rust has no destructors you call by hand; instead the `Drop` trait
/// runs code the moment a value goes out of scope, on *every* exit path
/// — normal return, early `return`, `?`, or a panic unwinding the
/// stack. Wrapping the temp dir in one of these means a build that
/// fails, times out, or panics still leaves nothing behind. This is the
/// RAII pattern (Resource Acquisition Is Initialisation) that C++ calls
/// the same name; Rust makes it the default way to manage resources.
///
/// The last build to finish also removes the shared `base`, so a node
/// keeps no empty directory in its `$TMPDIR` (#3151).
struct ScopedDir {
    path: std::path::PathBuf,
    base: std::path::PathBuf,
}

impl ScopedDir {
    /// Create a unique per-build directory under `base`. The random
    /// suffix means two concurrent builds of the *same* context digest
    /// never share a directory (the old digest-derived path did).
    fn new(base: &std::path::Path, build_id: u64) -> std::io::Result<Self> {
        let suffix: u64 = rand::random();
        let path = base.join(format!("{build_id}-{suffix:016x}"));
        // Another build's drop may remove the empty base between
        // `create_dir_all` making it and making `path` beneath it; then
        // the directory is simply made again.
        let mut attempts = 0;
        loop {
            match std::fs::create_dir_all(&path) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound && attempts < 3 => {
                    attempts += 1;
                }
                result => break result?,
            }
        }
        Ok(Self {
            path,
            base: base.to_path_buf(),
        })
    }

    fn path(&self) -> &std::path::Path {
        &self.path
    }
}

impl Drop for ScopedDir {
    /// A build context can hold thousands of files, and the value is
    /// dropped in async code, so inside a runtime the delete goes to the
    /// blocking pool rather than stalling the worker it was dropped on
    /// (#1871). Outside one there's no worker to stall.
    fn drop(&mut self) {
        let path = std::mem::take(&mut self.path);
        let base = std::mem::take(&mut self.base);
        let remove = move || {
            let _ = std::fs::remove_dir_all(path);
            // `remove_dir` only removes an empty directory, so the base
            // stays while another build still has its directory there.
            let _ = std::fs::remove_dir(base);
        };
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => {
                runtime.spawn_blocking(remove);
            }
            Err(_) => remove(),
        }
    }
}

/// Why a capped context download stopped short.
enum DownloadError {
    /// The body exceeded the configured byte cap.
    TooLarge,
    /// A transport or disk error.
    Io(String),
}

/// Stream a context download to `path`, aborting once more than
/// `max_bytes` have arrived (JOB6). Counting bytes as they stream keeps
/// peak memory bounded — the whole body is never buffered.
async fn download_to_file_capped(
    response: reqwest::Response,
    path: &std::path::Path,
    max_bytes: u64,
) -> Result<(), DownloadError> {
    use futures_util::StreamExt as _;
    use tokio::io::AsyncWriteExt as _;

    let mut file = crate::off_runtime_drop::create(path)
        .await
        .map_err(|e| DownloadError::Io(e.to_string()))?;
    let mut stream = response.bytes_stream();
    let mut written = 0u64;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| DownloadError::Io(e.to_string()))?;
        written += chunk.len() as u64;
        if written > max_bytes {
            return Err(DownloadError::TooLarge);
        }
        file.write_all(&chunk)
            .await
            .map_err(|e| DownloadError::Io(e.to_string()))?;
    }
    file.flush()
        .await
        .map_err(|e| DownloadError::Io(e.to_string()))?;
    Ok(())
}

/// Read a response body into memory, aborting past `max_bytes`.
async fn read_body_capped(response: reqwest::Response, max_bytes: u64) -> Result<Vec<u8>, String> {
    use futures_util::StreamExt as _;
    let mut stream = response.bytes_stream();
    let mut body = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| e.to_string())?;
        if body.len() as u64 + chunk.len() as u64 > max_bytes {
            return Err(format!("body exceeds the {max_bytes} byte limit"));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// Why a bounded subprocess run failed to produce output.
enum BoundedError {
    /// The process outlived its timeout and was killed.
    Timeout,
    /// The process could not be spawned or waited on.
    Spawn(std::io::Error),
}

/// How long [`kill_process_group`] keeps killing a timed-out build's
/// process group before giving up on it.
#[cfg(unix)]
const GROUP_SWEEP_LIMIT: std::time::Duration = std::time::Duration::from_secs(1);

/// SIGKILL an entire process group by its leader pid until it has no
/// members left, for at most [`GROUP_SWEEP_LIMIT`] (JOB6). Buildah spawns
/// children; killing only the parent orphans them. We put the build in
/// its own process group and signal the whole group.
///
/// One kill can miss a process that a member was forking at that moment,
/// so we keep killing until `killpg` answers ESRCH, as
/// `lettuce::subprocess` does (#461, #2347). The leader's pid stays
/// reserved as the group id while any member is left (POSIX never reuses
/// a pid that still names a process group), so this reaches only the
/// build's own processes, and the first ESRCH ends the sweep. A killed
/// member counts until its new parent reaps it, which is usually at once;
/// the limit only stops a slow reaper from holding the call.
#[cfg(unix)]
async fn kill_process_group(pid: u32) {
    use nix::errno::Errno;
    use nix::sys::signal::{Signal, killpg};
    use nix::unistd::Pid;
    let group = Pid::from_raw(pid as i32);
    let deadline = tokio::time::Instant::now() + GROUP_SWEEP_LIMIT;
    let mut pause = std::time::Duration::from_millis(1);
    while killpg(group, Signal::SIGKILL) != Err(Errno::ESRCH)
        && tokio::time::Instant::now() < deadline
    {
        tokio::time::sleep(pause).await;
        pause = (pause * 2).min(std::time::Duration::from_millis(20));
    }
}

/// How a subprocess ended, and the end of what it printed.
struct Finished {
    status: std::process::ExitStatus,
    /// Its last [`FAILURE_LINES`] lines, stdout and stderr together, in the
    /// order it printed them.
    tail: String,
}

/// Read `output` to its end, keeping only its last [`FAILURE_BYTES`].
async fn read_tail(mut output: tokio::net::unix::pipe::Receiver) -> std::io::Result<String> {
    use tokio::io::AsyncReadExt;

    let mut kept = Vec::new();
    let mut cut = false;
    let mut chunk = vec![0; 16 * 1024];
    loop {
        let read = output.read(&mut chunk).await?;
        if read == 0 {
            break;
        }
        kept.extend_from_slice(&chunk[..read]);
        if kept.len() > FAILURE_BYTES {
            kept.drain(..kept.len() - FAILURE_BYTES);
            cut = true;
        }
    }
    // The cut can fall inside a character, which shows as U+FFFD.
    let text = String::from_utf8_lossy(&kept);
    let text = if cut {
        text.trim_start_matches('\u{fffd}')
    } else {
        &text
    };
    let lines: Vec<&str> = text.trim_end().lines().collect();
    Ok(lines[lines.len().saturating_sub(FAILURE_LINES)..].join("\n"))
}

/// Run a subprocess in `dir`, bounded by `timeout`. On Unix the child
/// leads its own process group and `kill_on_drop` is a backstop, so a
/// timeout kills Buildah *and its children*, not just the parent (JOB6).
async fn run_bounded(
    program: &str,
    args: &[String],
    dir: &std::path::Path,
    timeout: std::time::Duration,
) -> Result<Finished, BoundedError> {
    // One pipe for both streams, so what it printed stays in order.
    let (reader, writer) = std::io::pipe().map_err(BoundedError::Spawn)?;
    let output = tokio::net::unix::pipe::Receiver::from_owned_fd(reader.into())
        .map_err(BoundedError::Spawn)?;
    let mut command = tokio::process::Command::new(program);
    command
        .args(args)
        .current_dir(dir)
        .stdout(writer.try_clone().map_err(BoundedError::Spawn)?)
        .stderr(writer)
        .kill_on_drop(true);
    #[cfg(unix)]
    command.process_group(0);

    let mut child = command.spawn().map_err(BoundedError::Spawn)?;
    // It holds the pipe's write ends, and the read below ends only once the
    // last of them is closed.
    drop(command);
    #[cfg(unix)]
    let pid = child.id();

    // Read while it runs: a full pipe would stop it.
    let finished = async { tokio::try_join!(child.wait(), read_tail(output)) };
    match tokio::time::timeout(timeout, finished).await {
        Ok(Ok((status, tail))) => Ok(Finished { status, tail }),
        Ok(Err(e)) => Err(BoundedError::Spawn(e)),
        Err(_) => {
            // Dropping `child` SIGKILLs the direct child (`kill_on_drop`)
            // and leaves tokio to reap it; the group kill
            // reaches its grandchildren too, and keeps going until the
            // group is empty.
            drop(child);
            #[cfg(unix)]
            if let Some(pid) = pid {
                kill_process_group(pid).await;
            }
            Err(BoundedError::Timeout)
        }
    }
}

/// What to do when no node can build: the end of [`no_builder_error`].
const NO_BUILDER_WAYS_OUT: &str = "Build the image on a machine with Docker, Podman or Buildah \
     and push it into Pickle, as in `docker push <node>:5050/<name>:<tag>` with a deployer token \
     (`relish manual images`, under Pushing with docker, podman, skopeo or crane), or add \
     a node with Buildah (an appliance, or a Linux node with the buildah package) to the \
     cluster to build here";

/// Why a build was refused when neither this node nor any peer that answered
/// has Buildah, and what to do instead. `unheard` names the nodes that
/// didn't say: one of them may have it.
///
/// The quickstart guest and the appliance image both ship Buildah (#2144),
/// so this usually comes from a cluster of Linux servers set up without it.
/// The ways out are building elsewhere and pushing into Pickle, which takes
/// any OCI client, or joining a node that can build: bun hands a build to
/// any peer that reports Buildah.
pub fn no_builder_error(unheard: &[&str]) -> String {
    let why = match unheard {
        [] => "no node in this cluster has Buildah on its PATH".to_string(),
        names => format!(
            "no node that answered has Buildah on its PATH, and {} didn't answer. \
             Try again once {} back",
            super::api::build_platforms::listed(names),
            if names.len() == 1 { "it's" } else { "they're" },
        ),
    };
    format!("no builder available: {why}. {NO_BUILDER_WAYS_OUT}")
}

/// Whether `program --version` succeeds, or `None` when it hasn't answered
/// within `deadline`.
async fn probe_buildah(program: &std::path::Path, deadline: std::time::Duration) -> Option<bool> {
    let output = tokio::process::Command::new(program)
        .arg("--version")
        .stdin(std::process::Stdio::null())
        // Giving up on it mustn't leave it running.
        .kill_on_drop(true)
        .output();
    let answer = tokio::time::timeout(deadline, output).await.ok()?;
    Some(answer.is_ok_and(|out| out.status.success()))
}

/// Why a build was refused when this node's own Buildah didn't answer within
/// `waited` and no peer that answered can build. It says nothing of Buildah
/// being absent: a slow answer is usually a busy node, and trying again is
/// the way out.
pub fn silent_builder_error(waited: std::time::Duration) -> String {
    format!(
        "no builder available: Buildah on this node didn't answer within {} s, and no other \
         node that answered has it. Try again",
        waited.as_secs()
    )
}

/// The last answer a probe gave, and when.
type LastAnswer = tokio::sync::Mutex<Option<(std::time::Instant, Option<bool>)>>;

/// What this node's capability report says of Buildah. Any token may ask for
/// the report, so the answer is kept for as long as the report is.
pub(crate) async fn reported_buildah() -> Option<bool> {
    static LAST: LastAnswer = LastAnswer::const_new(None);
    last_answer_or(
        &LAST,
        probe_buildah("buildah".as_ref(), BUILDAH_PROBE_TIMEOUT),
    )
    .await
}

/// The answer in `last` while it's fresh, or else `probe`'s. Holding the lock
/// while it runs keeps it to one probe at a time.
async fn last_answer_or(
    last: &LastAnswer,
    probe: impl Future<Output = Option<bool>>,
) -> Option<bool> {
    let fresh_for = std::time::Duration::from_millis(CAPABILITY_TTL_MILLIS);
    let mut last = last.lock().await;
    if let Some((at, answer)) = *last
        && at.elapsed() < fresh_for
    {
        return answer;
    }
    let answer = probe.await;
    *last = Some((std::time::Instant::now(), answer));
    answer
}

// ---------------------------------------------------------------------------
// Peer builder selection and context transfer
// ---------------------------------------------------------------------------

/// A peer that can run a build: where its API lives and where its
/// registry listens. Both derive from the membership table and this
/// node's own config — never from request data (JOB2/D18).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerBuilder {
    /// The peer's Bun API base URL.
    pub api_url: String,
    /// The peer's Pickle registry as `host:port` (cluster registry
    /// ports are uniform, like API ports).
    pub registry_address: String,
}

/// All capable peer builders, in membership order: every member that
/// `can_build` says can, excluding this node. Multiple candidates make
/// builder failure retryable (D18).
pub fn find_peer_builders(
    members: &[super::api::NodeMembershipInfo],
    can_build: impl Fn(&str) -> bool,
    self_name: Option<&str>,
    cluster_http: &crate::cluster::ClusterHttp,
    registry_port: u16,
) -> Vec<PeerBuilder> {
    members
        .iter()
        .filter(|m| Some(m.node_id.0.as_str()) != self_name)
        .filter(|m| can_build(&m.node_id.0))
        .map(|m| PeerBuilder {
            api_url: cluster_http.url(&m.address.to_string(), ""),
            registry_address: format!("{}:{registry_port}", m.address.ip()),
        })
        .collect()
}

/// Copy the build-context blob from this node's registry to a peer
/// builder's registry (12b.2, the JOB5 residual). Locally-uploaded
/// `_buildcontext` blobs are bare blobs — no manifest, so no holder
/// record, no replication — which means a delegated builder's own
/// registry has never heard of them. Transferring the blob at
/// delegation time closes that gap without inventing request-supplied
/// registry endpoints: both addresses derive from config + membership.
///
/// `bearer` is the internal service token: on a routable cluster the registry
/// authorises both the local read and the builder-side write by that token, so
/// it rides on every request here (B1).
#[allow(clippy::too_many_arguments)]
pub async fn transfer_context_to_builder(
    client: &reqwest::Client,
    registry_scheme: &str,
    local_registry_port: u16,
    builder_registry_address: &str,
    digest: &str,
    max_bytes: u64,
    bearer: Option<&str>,
) -> Result<(), String> {
    let with_bearer = |req: reqwest::RequestBuilder| match bearer {
        Some(token) => req.bearer_auth(token),
        None => req,
    };

    // Skip the copy if the builder already holds the blob.
    let peer_blob_url = crate::pickle::build::context_download_url_at(
        registry_scheme,
        builder_registry_address,
        digest,
    );
    if let Ok(response) = with_bearer(client.head(&peer_blob_url)).send().await
        && response.status().is_success()
    {
        return Ok(());
    }

    let local_url =
        crate::pickle::build::context_download_url(registry_scheme, local_registry_port, digest);
    let response = with_bearer(client.get(&local_url))
        .send()
        .await
        .map_err(|e| format!("local registry unreachable: {e}"))?;
    if !response.status().is_success() {
        return Err(format!(
            "context blob {digest} not found in the local registry"
        ));
    }
    let body = read_body_capped(response, max_bytes)
        .await
        .map_err(|e| format!("context read failed: {e}"))?;

    let upload_url = crate::pickle::build::context_upload_url_at(
        registry_scheme,
        builder_registry_address,
        digest,
    );
    let response = with_bearer(client.post(&upload_url).body(body))
        .send()
        .await
        .map_err(|e| format!("builder registry unreachable: {e}"))?;
    if !response.status().is_success() {
        return Err(format!(
            "builder registry refused the context blob: {}",
            response.status()
        ));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Signing
// ---------------------------------------------------------------------------

/// A persistent code-signing identity, provisioned once and reused across
/// builds.
///
/// The old path minted a fresh ephemeral CSR on *every* build. That's a new
/// key and a new certificate per artefact — wasteful, and it means there's
/// no stable "who signs our images" identity to pin a policy on. This holds
/// one code-signing identity (private key, CA-issued leaf cert with the
/// code-signing EKU, and the intermediate + root chain) so every build signs
/// under the same SPIFFE identity, and IMG3's identity binding has something
/// stable to check.
#[derive(Clone)]
pub struct BuildSigner {
    /// SPIFFE URI this signer certifies as (`spiffe://…/job/build-signer`).
    pub spiffe_uri: crate::sesame::types::SpiffeUri,
    // NOTE: `private_key_der` is deliberately excluded from `Debug` (see the
    // hand-written impl below) so key material never lands in a log line.
    /// DER private key (kept in memory only, never persisted to Raft).
    pub private_key_der: Vec<u8>,
    /// The council-issued leaf certificate, carrying the code-signing EKU.
    pub cert_der: Vec<u8>,
    /// The Workload CA certificate (the leaf's issuer).
    pub workload_ca_cert_der: Vec<u8>,
    /// The Root CA certificate (the trust anchor).
    pub root_ca_cert_der: Vec<u8>,
}

impl std::fmt::Debug for BuildSigner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BuildSigner")
            .field("spiffe_uri", &self.spiffe_uri)
            .field("private_key_der", &"<redacted>")
            .field("cert_der_len", &self.cert_der.len())
            .finish()
    }
}

/// The SPIFFE identity every build in a namespace signs under. Stable across
/// builds so the persistent signer and IMG3's identity binding agree.
pub fn build_signer_uri(trust_domain: &str, namespace: &str) -> crate::sesame::types::SpiffeUri {
    crate::sesame::types::SpiffeUri {
        trust_domain: trust_domain.to_string(),
        namespace: namespace.to_string(),
        workload_type: crate::sesame::types::WorkloadType::Job,
        name: "build-signer".to_string(),
    }
}

/// Whether a cached signer has useful current authority. Renew with at most a
/// day's lead time, bounded by half the leaf's lifetime for a nearly expired CA.
fn build_signer_needs_renewal(signer: &BuildSigner) -> bool {
    let Ok((_, leaf)) = x509_parser::parse_x509_certificate(&signer.cert_der) else {
        return true;
    };
    let now = time::OffsetDateTime::now_utc().unix_timestamp();
    let validity = leaf.validity();
    let lifetime = validity.not_after.timestamp() - validity.not_before.timestamp();
    let margin = (lifetime / 2).clamp(0, 24 * 3600);
    validity.not_after.timestamp() <= now + margin
        || crate::sesame::cert::validate_chain(
            &signer.cert_der,
            &signer.workload_ca_cert_der,
            &signer.root_ca_cert_der,
        )
        .is_err()
}

/// Return the cached build signer for `namespace`, provisioning one via the
/// council initially and before certificate expiry. Reused across builds: two builds in the same
/// namespace share a single signing identity rather than minting a fresh
/// ephemeral CSR each time.
pub async fn get_or_provision_build_signer(
    cache: &tokio::sync::Mutex<HashMap<String, BuildSigner>>,
    council: &crate::council::CouncilNode,
    trust_domain: &str,
    namespace: &str,
    node_name: &str,
) -> Result<BuildSigner, String> {
    let mut guard = cache.lock().await;
    if let Some(existing) = guard.get(namespace)
        && !build_signer_needs_renewal(existing)
    {
        return Ok(existing.clone());
    }

    let uri = build_signer_uri(trust_domain, namespace);
    let (csr_der, key_der) = crate::sesame::identity::create_workload_csr(&uri)
        .map_err(|e| format!("csr generation failed: {e}"))?;
    // The leaf must carry the code-signing EKU so it can vouch for images.
    let signed = council
        .sign_workload_csr(
            &csr_der,
            &uri,
            crate::sesame::identity::CertUsage::CodeSigning,
            trust_domain,
            node_name,
            "build-signer",
        )
        .await
        .map_err(|e| format!("csr signing failed: {e}"))?;

    let signer = BuildSigner {
        spiffe_uri: uri,
        private_key_der: key_der,
        cert_der: signed.cert_der,
        workload_ca_cert_der: signed.workload_ca_cert_der,
        root_ca_cert_der: signed.root_ca_cert_der,
    };
    guard.insert(namespace.to_string(), signer.clone());
    Ok(signer)
}

/// Sign a pushed manifest digest with the persistent build-signer identity
/// and attach the signature via Raft (JOB7).
///
/// The signer's leaf carries the code-signing EKU and a stable SPIFFE
/// identity, so a keyless signature over it passes the full deploy-time
/// check (IMG3): chain-to-root, validity, EKU, and identity binding. The
/// signature is verified locally before it is attached, and an
/// `AttachSignature` for a digest the catalogue doesn't know is refused by
/// the state machine, not silently dropped.
pub async fn sign_pushed_image(
    council: &crate::council::CouncilNode,
    signer: &BuildSigner,
    digest: &crate::pickle::types::Digest,
) -> Result<(), String> {
    let signature = crate::pickle::signing::create_keyless_signature(
        digest,
        &signer.cert_der,
        &signer.private_key_der,
        std::slice::from_ref(&signer.workload_ca_cert_der),
        "reliaburger-council",
        &signer.spiffe_uri.to_uri(),
    )
    .map_err(|e| format!("signature creation failed: {e}"))?;

    // Self-check before attaching: the signature must verify against
    // the cluster root CA — the exact check enforcement runs.
    crate::pickle::signing::verify_signature(
        &signature,
        digest,
        &crate::config::node::TrustPolicySection::default(),
        std::slice::from_ref(&signer.root_ca_cert_der),
        None,
    )
    .map_err(|e| format!("signature failed verification against the cluster ca: {e}"))?;

    let attach = crate::pickle::types::AttachSignature {
        manifest_digest: digest.clone(),
        signature,
    };
    match council
        .write(crate::council::types::RaftRequest::AttachSignature(attach))
        .await
    {
        Ok(crate::council::types::CouncilResponse::Refused { reason }) => {
            Err(format!("signature attach refused: {reason}"))
        }
        Ok(_) => Ok(()),
        Err(e) => Err(format!("signature attach failed: {e}")),
    }
}

// ---------------------------------------------------------------------------
// The build runner
// ---------------------------------------------------------------------------

/// Everything `run_build` needs, bundled so the spawned task owns its
/// dependencies. Built from `ApiState` on the handler path; tests can
/// construct it directly.
#[derive(Clone)]
pub struct BuildRunnerContext {
    /// The handler state (durable tracking, council, catalog, config).
    pub api: ApiState,
}

/// The lifted build body: fetch the context blob from the local
/// registry, extract, run `buildah bud` and export the image (bounded by
/// `[images] build_timeout_secs`), prune Buildah's storage, upload the image
/// to Pickle, then sign every pushed manifest.
/// When `[images.trust_policy] require_signatures` is set, signing is
/// part of the terminal-state definition: no trusted signature, no
/// `Completed` (JOB7). Every failure lands in the tracker with a
/// reason; nothing is reported over HTTP from here.
pub async fn run_build(request: BuildSubmitRequest, build_id: u64, ctx: BuildRunnerContext) {
    let outcome = run_build_inner(&request, build_id, &ctx).await;
    match outcome {
        Ok(image) => {
            finish_build_state(&ctx.api, build_id, BuildState::Completed { image }).await;
        }
        Err(reason) => {
            crate::diag!("{}", failure_log_line(build_id, &request.name, &reason));
            finish_build_state(&ctx.api, build_id, BuildState::Failed { reason }).await;
        }
    }
    ctx.api.active_builds.lock().await.remove(&build_id);
}

/// What the node's log says about a failed build: the reason's first line,
/// which says what failed. What the build printed comes after it and stays in
/// the build's status, because the log isn't separated by namespace.
fn failure_log_line(build_id: u64, name: &str, reason: &str) -> String {
    let line = format!("bun: build {build_id} ({name}) failed: ");
    match reason.split_once('\n') {
        Some((what, _)) => {
            let what = what.trim_end_matches(':');
            format!("{line}{what}; the build's status has the output")
        }
        None => line + reason,
    }
}

async fn run_build_inner(
    request: &BuildSubmitRequest,
    build_id: u64,
    ctx: &BuildRunnerContext,
) -> Result<String, String> {
    let state = &ctx.api;
    // A unique, self-cleaning build directory. `ScopedDir::drop` removes
    // it on every exit path below, so no failure leaves a stray context.
    let base = std::env::temp_dir().join("reliaburger-build");
    let build_dir = tokio::task::spawn_blocking(move || ScopedDir::new(&base, build_id))
        .await
        .map_err(|e| format!("failed to create build directory: {e}"))?
        .map_err(|e| format!("failed to create build directory: {e}"))?;
    // The tar lands beside the context, not inside it, so `context.tar`
    // never becomes part of the build.
    let tar_path = build_dir.path().join("context.tar");
    let ctx_dir = build_dir.path().join("ctx");
    // buildah exports the built image here as an OCI image layout; the runner
    // then uploads it to the local registry with the service-token bearer,
    // because buildah cannot authenticate a `docker://` push itself (B1).
    let oci_dir = build_dir.path().join("oci");

    // The registry destination is the node's own config, never the
    // request (JOB2): a caller cannot point this privileged process at
    // an arbitrary localhost service.
    let job = crate::pickle::build::execute_build(
        &request.spec,
        &request.context_digest,
        Some(state.registry_port),
    )
    .map_err(|e| format!("invalid build spec: {e}"))?;

    // Stream the context blob to disk with a hard byte cap (no whole-body
    // buffer), then extract through the hardened unpacker (bounds
    // size/entries, rejects traversal/symlinks, strips setuid) off the
    // async runtime.
    let context_url = crate::pickle::build::context_download_url(
        state.registry_scheme,
        state.registry_port,
        &request.context_digest,
    );
    // The cluster client, not a bare `reqwest::get`: over TLS the registry
    // presents a cluster-CA certificate that a default client won't trust.
    // The service-token bearer is required too — on a routable cluster the
    // registry bind is the wildcard (not loopback), so `require_read_auth`
    // is on and even this localhost read needs a principal (B1).
    let mut context_request = state.cluster_http.client().get(&context_url);
    if let Some(token) = &state.service_token {
        context_request = context_request.bearer_auth(token);
    }
    let response = match context_request.send().await {
        Ok(response) if response.status().is_success() => response,
        _ => {
            return Err(format!(
                "context blob {} not found in the registry",
                request.context_digest
            ));
        }
    };
    match download_to_file_capped(response, &tar_path, state.max_context_bytes).await {
        Ok(()) => {}
        Err(DownloadError::TooLarge) => {
            return Err(format!(
                "build context exceeds the {} byte limit",
                state.max_context_bytes
            ));
        }
        Err(DownloadError::Io(e)) => return Err(format!("context read failed: {e}")),
    }

    let extract_path = ctx_dir.clone();
    let dockerfile = request.spec.dockerfile.clone();
    let max_context_bytes = state.max_context_bytes;
    let extracted = tokio::task::spawn_blocking(move || {
        let file = std::fs::File::open(&tar_path)?;
        crate::pickle::build::unpack_context(
            std::io::BufReader::new(file),
            &extract_path,
            max_context_bytes,
        )?;
        // Prove the Dockerfile resolves inside the extracted context
        // before Buildah ever reads it (JOB6).
        crate::pickle::build::confine_dockerfile(&extract_path, &dockerfile)?;
        Ok::<_, crate::pickle::build::BuildError>(())
    })
    .await;
    match extracted {
        Ok(Ok(())) => {}
        Ok(Err(e)) => return Err(format!("failed to prepare build context: {e}")),
        Err(e) => return Err(format!("context extraction task failed: {e}")),
    }

    // Build and export under the node's build lock, then prune what the build
    // left in Buildah's storage whatever the outcome. The export is a local
    // OCI layout in `oci_dir` (outside Buildah's storage), so the upload
    // after the lock can't be disturbed by the next build's pruning.
    let exported = {
        let _build_lock = state.build_lock.lock().await;
        let exported = run_buildah_stages(&job, &ctx_dir, &oci_dir, &state.build).await;
        prune_build_storage(&job, &ctx_dir, &state.build).await;
        exported
    };
    exported?;

    // A multi-platform build must have exported every platform it asked for:
    // `buildah push` of a manifest list once exported only the builder's own.
    // Buildah can stamp the builder stage's variant on every platform
    // (`linux/amd64/v8`); drop it before anything reads the index.
    let layout_dir = oci_dir.clone();
    let layout = tokio::task::spawn_blocking(move || {
        crate::pickle::build::drop_foreign_platform_variants(&layout_dir)?;
        crate::pickle::build::read_oci_layout(&layout_dir)
    })
    .await
    .map_err(|e| format!("reading the exported image failed: {e}"))?
    .map_err(|e| e.to_string())?;
    crate::pickle::build::check_exported_platforms(&job.platforms, &layout)
        .map_err(|e| e.to_string())?;

    // Upload the exported OCI layout to the local registry, presenting the
    // service-token bearer. Pickle authorises registry writes by that bearer,
    // which `buildah push` has no way to send (B1).
    let published = crate::pickle::build::upload_oci_layout(
        &state.cluster_http.client(),
        state.registry_scheme,
        state.registry_port,
        &job.destination.name,
        &job.destination.tag,
        &oci_dir,
        state.service_token.as_deref(),
    )
    .await
    .map_err(|e| e.to_string())?;

    // Sign what was pushed so it deploys under require_signatures. With the
    // policy set, signing is part of success (JOB7); without it, a failure is
    // a warning and the unsigned image stays useful.
    match sign_published_image(state, build_id, request, &job, &published).await {
        Ok(()) => {}
        Err(reason) if state.require_signatures => {
            return Err(format!(
                "image pushed but the trust policy requires signatures and signing failed: {reason}"
            ));
        }
        Err(reason) => {
            crate::diag!(
                "bun: build {build_id}: image pushed but unsigned ({reason}); \
                 deploys need require_signatures = false"
            );
        }
    }

    Ok(format!("{}:{}", job.destination.name, job.destination.tag))
}

/// How much of a failed build's output its reason keeps: the last lines, and
/// no more bytes than this. Forty lines hold a compiler's first error as well
/// as its summary; the reason is stored in the council with the build.
const FAILURE_LINES: usize = 40;
const FAILURE_BYTES: usize = 4096;

/// Run `buildah bud` and the export into `oci_dir`, each bounded by the
/// per-stage timeout, on the node's own Buildah storage.
async fn run_buildah_stages(
    job: &crate::pickle::build::BuildahJob,
    ctx_dir: &std::path::Path,
    oci_dir: &std::path::Path,
    settings: &BuildSettings,
) -> Result<(), String> {
    use crate::pickle::build::{buildah_export_to_oci_args, with_buildah_storage};

    let timeout = std::time::Duration::from_secs(settings.timeout_secs);
    // The clustered push does not go over `docker://` (buildah cannot present
    // the service-token bearer Pickle requires): buildah exports the image to
    // a local OCI layout and the runner uploads it afterwards (B1).
    let stages = [
        (
            "build",
            with_buildah_storage(&job.build_cmd, &settings.storage),
        ),
        (
            "export",
            with_buildah_storage(&buildah_export_to_oci_args(job, oci_dir), &settings.storage),
        ),
    ];
    for (label, cmd) in &stages {
        let Some((program, args)) = cmd.split_first() else {
            continue;
        };
        match run_bounded(program, args, ctx_dir, timeout).await {
            Ok(out) if out.status.success() => {}
            Ok(out) => {
                // The output starts on the second line: `failure_log_line`
                // keeps only the first.
                return Err(format!(
                    "buildah {label} failed ({}):\n{}",
                    out.status, out.tail
                ));
            }
            Err(BoundedError::Timeout) => {
                return Err(format!(
                    "buildah {label} exceeded build_timeout_secs ({}s)",
                    timeout.as_secs()
                ));
            }
            Err(BoundedError::Spawn(e)) => {
                return Err(format!("failed to run buildah {label}: {e}"));
            }
        }
    }
    Ok(())
}

/// Remove what a build left in Buildah's storage: its containers, its own
/// image or manifest list and every unnamed image. If the storage is still
/// over `[images] build_cache_max_bytes` afterwards, empty the image cache.
///
/// Runs after every build, success or failure, while the caller holds the
/// build lock. A cleanup step that fails (removing the image a failed build
/// never produced, say) is logged and never fails the build.
async fn prune_build_storage(
    job: &crate::pickle::build::BuildahJob,
    ctx_dir: &std::path::Path,
    settings: &BuildSettings,
) {
    use crate::pickle::build::{
        buildah_cache_wipe_args, buildah_cleanup_commands, storage_size_bytes, with_buildah_storage,
    };

    let timeout = std::time::Duration::from_secs(settings.timeout_secs);
    for cmd in buildah_cleanup_commands(job) {
        run_cleanup_command(
            &with_buildah_storage(&cmd, &settings.storage),
            ctx_dir,
            timeout,
        )
        .await;
    }

    let root = settings.storage.root.clone();
    let size = match tokio::task::spawn_blocking(move || storage_size_bytes(&root)).await {
        Ok(Ok(size)) => size,
        Ok(Err(e)) => {
            crate::diag!("bun: build cleanup: measuring Buildah storage failed: {e}");
            return;
        }
        Err(e) => {
            crate::diag!("bun: build cleanup: measuring Buildah storage failed: {e}");
            return;
        }
    };
    if size > settings.cache_max_bytes {
        crate::diag!(
            "bun: build cleanup: Buildah storage holds {size} bytes, over the {} byte cache cap; \
             removing every cached image",
            settings.cache_max_bytes
        );
        let wipe = with_buildah_storage(&buildah_cache_wipe_args(), &settings.storage);
        run_cleanup_command(&wipe, ctx_dir, timeout).await;
    }
}

/// Run one cleanup command, logging instead of failing.
async fn run_cleanup_command(cmd: &[String], dir: &std::path::Path, timeout: std::time::Duration) {
    let Some((program, args)) = cmd.split_first() else {
        return;
    };
    match run_bounded(program, args, dir, timeout).await {
        Ok(out) if out.status.success() => {}
        Ok(out) => {
            crate::diag!(
                "bun: build cleanup: `{}` failed: {}",
                cmd.join(" "),
                out.tail
            );
        }
        Err(BoundedError::Timeout) => {
            crate::diag!("bun: build cleanup: `{}` timed out", cmd.join(" "));
        }
        Err(BoundedError::Spawn(e)) => {
            crate::diag!("bun: build cleanup: `{}` did not start: {e}", cmd.join(" "));
        }
    }
}

/// Sign every manifest a build published: the image (or image index) the tag
/// names, and for a multi-platform build each platform's manifest.
///
/// A deploy verifies the manifest its tag names and pins that digest. For a
/// multi-platform image that is the index, and the index's bytes name each
/// platform manifest by digest, so its signature already covers the platform
/// a node pulls. Signing the platform manifests too means a reference pinned
/// to one platform's digest verifies as well.
async fn sign_published_image(
    state: &ApiState,
    build_id: u64,
    request: &BuildSubmitRequest,
    job: &crate::pickle::build::BuildahJob,
    published: &crate::pickle::build::OciLayoutImage,
) -> Result<(), String> {
    if state.council.is_none() {
        return Err("no council available for signing".to_string());
    }
    let tagged = pushed_manifest_digest(state, &job.destination.name, &job.destination.tag)
        .await
        .ok_or_else(|| "pushed image not found in the catalogue".to_string())?;
    if tagged.as_str() != published.top.digest {
        return Err(format!(
            "the catalogue tags {} at {}, not the pushed {}",
            job.destination.tag,
            tagged.as_str(),
            published.top.digest
        ));
    }
    // Only the leader can sign, so a build on a follower asks it (#331).
    let sign = BuildSignRequest {
        build_id,
        namespace: request
            .spec
            .namespace
            .clone()
            .unwrap_or_else(|| "default".to_string()),
        digests: published
            .manifest_digests()
            .into_iter()
            .map(str::to_string)
            .collect(),
    };
    request_build_signatures(state, &sign).await
}

/// The manifest digest the push landed under, from the local catalog
/// (shared with the registry) or the replicated council catalog.
async fn pushed_manifest_digest(
    state: &ApiState,
    name: &str,
    tag: &str,
) -> Option<crate::pickle::types::Digest> {
    if let Some(catalog) = &state.pickle_catalog {
        let found = catalog
            .read()
            .await
            .get_manifest_by_tag(name, tag)
            .map(|manifest| manifest.digest.clone());
        if found.is_some() {
            return found;
        }
    }
    let council = state.council.as_ref()?;
    council
        .manifest_catalog()
        .await
        .get_manifest_by_tag(name, tag)
        .map(|manifest| manifest.digest.clone())
}

// ---------------------------------------------------------------------------
// Handlers
// ---------------------------------------------------------------------------

/// Parse a build request body, returning a 400 response on malformed
/// JSON or any unexpected field. `deny_unknown_fields` on the struct
/// means a smuggled `registry_port` (JOB2) is a 400, not a silent
/// no-op.
#[allow(clippy::result_large_err)]
fn parse_build_request(body: &str) -> Result<BuildSubmitRequest, Response> {
    serde_json::from_str(body).map_err(|e| {
        (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": format!("invalid build request: {e}") })),
        )
            .into_response()
    })
}

/// `POST /v1/build`: run locally when buildah is present, else
/// delegate to a peer that says it has Buildah (transferring the
/// context blob and retrying across candidates, D18/JOB5), else 503. A
/// spec that names no platform gets the cluster's here, so whichever node
/// builds is told which.
pub async fn build_submit_handler(
    State(state): State<ApiState>,
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    known: Option<axum::Extension<super::api::KnownMembers>>,
    body: String,
) -> Response {
    // Submitting a build is a Deployer action (AUTH2).
    if let Err(resp) =
        crate::sesame::auth::authorize(auth.as_deref(), crate::sesame::types::ApiRole::Deployer)
    {
        return resp;
    }
    let mut request = match parse_build_request(&body) {
        Ok(request) => request,
        Err(resp) => return resp,
    };

    // A build that declares a namespace pushes into that namespace or not
    // at all (#1066), whoever asks: a bare `pickle://api:v1` would land in a
    // repository every namespace pulls. `relish` checks this too, but this
    // is where the decision holds, so a raw API call can't skip it, and it
    // runs with or without a council.
    if let Err(e) = crate::config::build::check_destination_namespace(&request.spec) {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": e.to_string() })),
        )
            .into_response();
    }

    // Bind the push to the caller's namespace scope (AUTH1). The *destination's*
    // namespace decides who may push there — never a self-declared build field —
    // so a Deployer token scoped to namespace `a` cannot push an image into
    // namespace `b`'s repository. An unscoped token still pushes anywhere. This
    // runs before the council existence check so the scope gate applies in both
    // single-node and clustered mode. It is the registry's own repository
    // rule, so `relish build` and `docker push` agree on what a scoped token
    // may write (a bare name, which names no namespace, is refused to both).
    match crate::pickle::build::destination_repository(&request.spec) {
        Ok(repository) => {
            if let Err(denied) = crate::pickle::registry_auth::check_repository_scope(
                auth.as_deref(),
                &repository,
                crate::pickle::registry_auth::RepositoryAccess::WriteManifest,
            ) {
                return (StatusCode::FORBIDDEN, denied.to_string()).into_response();
            }
            // Under a `[permission]` block, pushing an app's image is a
            // deploy of that app (D5). A repository that names no namespace
            // could be anyone's, so only a cluster-wide grant covers it.
            let permissions = super::api::permission_map(&state).await;
            let granted = match crate::pickle::registry_auth::repository_namespace(&repository) {
                Some((namespace, app)) => crate::sesame::auth::authorize_permission(
                    auth.as_deref(),
                    crate::config::PermissionAction::Deploy,
                    app,
                    namespace,
                    &permissions,
                ),
                None => crate::sesame::auth::authorize_cluster_permission(
                    auth.as_deref(),
                    crate::config::PermissionAction::Deploy,
                    &permissions,
                ),
            };
            if let Err(resp) = granted {
                return resp;
            }
            let mut note = crate::bun::audit::AuditNote::default();
            note.details
                .insert("repository".to_string(), repository.to_string());
            if let Some((namespace, app)) =
                crate::pickle::registry_auth::repository_namespace(&repository)
            {
                note.app = Some(app.to_string());
                note.namespace = Some(namespace.to_string());
            }
            crate::bun::audit::annotate(note);
        }
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "error": e.to_string() })),
            )
                .into_response();
        }
    }

    // A build's `pickle://ns/name` destination must target an existing
    // namespace (12b.2 T6). Desired-state namespaces are the source of
    // truth; `default` is always available. Without a council this node
    // is single-node, so only the destination syntax is enforced.
    if let Some(council) = &state.council {
        let mut existing: Vec<String> = council
            .desired_state()
            .await
            .namespaces
            .keys()
            .cloned()
            .collect();
        existing.push("default".to_string());
        if let Err(e) = crate::pickle::build::check_namespace_scope(&request.spec, &existing) {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "error": e.to_string() })),
            )
                .into_response();
        }
    }

    // `None` is a Buildah that didn't answer in time, which isn't one that
    // is absent: a peer may still take the build, and if none can, the error
    // says which of the two it was.
    let probe = &state.build.probe;
    let local = probe_buildah(&probe.program, probe.deadline).await;
    if local == Some(true) {
        return accept_build(&state, known.as_deref(), request).await;
    }

    // Delegate to a capable peer, trying each candidate in turn (D18).
    // Ask the nodes themselves: their state reports reach only the leader,
    // and any node may take a build (#3442).
    let answers = ask_nodes(&state, known.as_deref()).await;
    let candidates = match &state.membership {
        Some(membership) => find_peer_builders(
            &membership.read().await,
            |node| answers.can_build(node),
            state.node_name.as_deref(),
            &state.cluster_http,
            state.registry_port,
        ),
        None => Vec::new(),
    };
    if candidates.is_empty() {
        let error = match local {
            None => silent_builder_error(probe.deadline),
            Some(_) => no_builder_error(&answers.unheard()),
        };
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({ "error": error })),
        )
            .into_response();
    }

    let platforms = answers.platforms_for(&request.spec);
    request.spec.platform.clone_from(&platforms.platforms);

    let mut last_error = String::new();
    for candidate in candidates {
        // The builder fetches the context from its *own* registry, so
        // the blob must be there before the run request lands (JOB5).
        if let Err(e) = transfer_context_to_builder(
            &state.cluster_http.client(),
            state.registry_scheme,
            state.registry_port,
            &candidate.registry_address,
            &request.context_digest,
            state.max_context_bytes,
            state.service_token.as_deref(),
        )
        .await
        {
            last_error = format!("context transfer to {} failed: {e}", candidate.api_url);
            crate::diag!("bun: build delegation: {last_error}");
            continue;
        }

        let mut proxied = state
            .cluster_http
            .client()
            .post(format!("{}/v1/build/run", candidate.api_url))
            .json(&request);
        if let Some(token) = &state.service_token {
            proxied = proxied.bearer_auth(token);
        }
        let response = match proxied.send().await {
            Ok(response) if response.status().is_success() => response,
            Ok(response) => {
                last_error = format!(
                    "builder {} refused the build: {}",
                    candidate.api_url,
                    response.status()
                );
                crate::diag!("bun: build delegation: {last_error}");
                continue;
            }
            Err(e) => {
                last_error = format!("builder {} unreachable: {e}", candidate.api_url);
                crate::diag!("bun: build delegation: {last_error}");
                continue;
            }
        };
        let remote: serde_json::Value = match response.json().await {
            Ok(value) => value,
            Err(e) => {
                last_error = format!("builder {} response unreadable: {e}", candidate.api_url);
                continue;
            }
        };
        let Some(remote_id) = remote["build_id"].as_u64() else {
            last_error = format!("builder {} rejected the build: {remote}", candidate.api_url);
            continue;
        };

        // Track locally as delegated, so the client polls one node.
        let record = BuildRecord {
            name: request.name.clone(),
            runner_node: None,
            state: BuildState::Delegated {
                url: candidate.api_url.clone(),
                remote_id,
            },
            created_at_epoch_secs: epoch_now_secs(),
            repository: crate::pickle::build::destination_repository(&request.spec).ok(),
        };
        return match register_build_record(&state, record).await {
            Ok(build_id) => accepted(build_id, platforms),
            Err(e) => (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(serde_json::json!({
                    "error": format!("build accepted by {} (remote id {remote_id}) but \
                                      tracking it failed: {e}", candidate.api_url)
                })),
            )
                .into_response(),
        };
    }

    (
        StatusCode::BAD_GATEWAY,
        Json(serde_json::json!({
            "error": format!("all capable builders failed; last error: {last_error}")
        })),
    )
        .into_response()
}

/// `POST /v1/build/run`: the builder-node endpoint — always local.
pub async fn build_run_handler(
    State(state): State<ApiState>,
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    known: Option<axum::Extension<super::api::KnownMembers>>,
    body: String,
) -> Response {
    let request = match parse_build_request(&body) {
        Ok(request) => request,
        Err(resp) => return resp,
    };
    // Reject a malformed context digest first (JOB2) — an unconditional shape
    // check with no side effects. This endpoint is reached by a delegating
    // peer, and the digest is later used to build a temp path; `Digest::new`
    // allows only `sha256:` + 64 hex, which cannot contain `.`/`/`.
    if let Err(e) = crate::pickle::types::Digest::new(&request.context_digest) {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": format!("invalid context digest: {e}") })),
        )
            .into_response();
    }
    // Node-to-node delegation only (JOB1): a build runs an arbitrary Buildah
    // context as a privileged process, so only a cluster node (system
    // principal) may drive it.
    if let Err(resp) = crate::sesame::auth::require_system(auth.as_deref()) {
        return resp;
    }
    let probe = &state.build.probe;
    let refusal = match probe_buildah(&probe.program, probe.deadline).await {
        Some(true) => None,
        Some(false) => Some("buildah is not on this node's PATH".to_string()),
        None => Some(format!(
            "buildah on this node didn't answer within {} s",
            probe.deadline.as_secs()
        )),
    };
    if let Some(error) = refusal {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({ "error": error })),
        )
            .into_response();
    }
    accept_build(&state, known.as_deref(), request).await
}

/// `POST /v1/build/track`: leader-side durable tracking for builds
/// running on nodes whose council handle is a follower (node-to-node
/// only). Proposes the operation to Raft and answers with the outcome.
pub async fn build_track_handler(
    State(state): State<ApiState>,
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    Json(request): Json<BuildTrackRequest>,
) -> Response {
    if let Err(resp) = crate::sesame::auth::require_system(auth.as_deref()) {
        return resp;
    }
    let Some(council) = &state.council else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({ "error": "no council on this node" })),
        )
            .into_response();
    };
    let raft_request = match &request {
        BuildTrackRequest::Register { record } => {
            crate::council::types::RaftRequest::BuildRegister {
                build: record.clone(),
            }
        }
        BuildTrackRequest::Update { build_id, state } => {
            crate::council::types::RaftRequest::BuildUpdate {
                build_id: *build_id,
                state: state.clone(),
            }
        }
    };
    match council.write(raft_request).await {
        Ok(crate::council::types::CouncilResponse::BuildRegistered { build_id }) => {
            Json(serde_json::json!({ "build_id": build_id })).into_response()
        }
        Ok(crate::council::types::CouncilResponse::Refused { reason }) => (
            StatusCode::CONFLICT,
            Json(serde_json::json!({ "error": reason })),
        )
            .into_response(),
        Ok(_) => Json(serde_json::json!({ "recorded": true })).into_response(),
        Err(e) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({ "error": format!("raft write failed: {e}") })),
        )
            .into_response(),
    }
}

/// 202 with the build's id and the platforms it builds for.
fn accepted(build_id: u64, platforms: PlatformChoice) -> Response {
    (
        StatusCode::ACCEPTED,
        Json(BuildAccepted {
            build_id,
            platforms,
        }),
    )
        .into_response()
}

/// Register + spawn a local build; answer 202 with the id and the
/// platforms, which the cluster chooses when the spec names none.
async fn accept_build(
    state: &ApiState,
    known: Option<&super::api::KnownMembers>,
    mut request: BuildSubmitRequest,
) -> Response {
    // Validate the context digest before it is ever used to build a path
    // (JOB2): `context_digest` reaches `run_build` from a peer over
    // `/v1/build/run` and is interpolated into a temp directory. A digest
    // like `sha256:../../x` would escape the build sandbox and the tar
    // unpack would run as a privileged process. `Digest::new` enforces
    // `sha256:` + 64 hex, so `.`/`/` can never appear.
    if let Err(e) = crate::pickle::types::Digest::new(&request.context_digest) {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": format!("invalid context digest: {e}") })),
        )
            .into_response();
    }

    // Validate the spec synchronously so a bad destination or an
    // escaping Dockerfile path (JOB6) is a 400 here, not a build that
    // 202s and then fails asynchronously.
    if let Err(e) = crate::pickle::build::validate_build(&request.spec) {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": format!("invalid build spec: {e}") })),
        )
            .into_response();
    }

    let platforms = platforms_for(state, known, &request.spec).await;
    request.spec.platform.clone_from(&platforms.platforms);

    let record = BuildRecord {
        name: request.name.clone(),
        runner_node: state.node_name.clone(),
        state: BuildState::Running,
        created_at_epoch_secs: epoch_now_secs(),
        repository: crate::pickle::build::destination_repository(&request.spec).ok(),
    };
    let build_id = match register_build_record(state, record).await {
        Ok(id) => id,
        Err(e) => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(serde_json::json!({
                    "error": format!("cluster build tracker unavailable: {e}")
                })),
            )
                .into_response();
        }
    };
    // Mark the runner live before answering, so a status read can never
    // see a Running record with no live runner on this node.
    state.active_builds.lock().await.insert(build_id);
    tokio::spawn(run_build(
        request,
        build_id,
        BuildRunnerContext { api: state.clone() },
    ));
    accepted(build_id, platforms)
}

/// Hold a scoped caller to the build's destination repository: a token
/// confined to some apps or namespaces may read only the builds that push
/// into them. A build whose repository names no namespace belongs to no
/// tenant, so only an unscoped caller may read it.
#[allow(clippy::result_large_err)]
fn authorize_build_read(
    auth: Option<&crate::sesame::auth::AuthContext>,
    record: &BuildRecord,
) -> Result<(), Response> {
    match record
        .repository
        .as_deref()
        .and_then(crate::pickle::registry_auth::repository_namespace)
    {
        Some((namespace, app)) => crate::sesame::auth::authorize_scoped(auth, app, namespace),
        None => crate::sesame::auth::require_unscoped(auth),
    }
}

/// `GET /v1/build/{id}`: local state, or a proxy read for delegated
/// builds. A `Running` record whose runner is this node but has no
/// live runner task means the node restarted mid-build: the record is
/// terminated honestly rather than reading `Running` forever (JOB4).
pub async fn build_status_handler(
    State(state): State<ApiState>,
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    AxumPath(build_id): AxumPath<u64>,
) -> Response {
    let Some(record) = lookup_build(&state, build_id).await else {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": format!("build {build_id} not found") })),
        )
            .into_response();
    };
    if let Err(resp) = authorize_build_read(auth.as_deref(), &record) {
        return resp;
    }

    match record.state {
        BuildState::Delegated { url, remote_id } => {
            let mut request = state
                .cluster_http
                .client()
                .get(format!("{url}/v1/build/{remote_id}"));
            if let Some(token) = &state.service_token {
                request = request.bearer_auth(token);
            }
            match request.send().await {
                Ok(response) => {
                    let status = StatusCode::from_u16(response.status().as_u16())
                        .unwrap_or(StatusCode::BAD_GATEWAY);
                    let body = response.bytes().await.unwrap_or_default();
                    (status, body).into_response()
                }
                Err(e) => (
                    StatusCode::BAD_GATEWAY,
                    Json(serde_json::json!({ "error": format!("builder unreachable: {e}") })),
                )
                    .into_response(),
            }
        }
        BuildState::Running
            if record.runner_node.is_some()
                && record.runner_node == state.node_name
                && !state.active_builds.lock().await.contains(&build_id) =>
        {
            let failed = BuildState::Failed {
                reason: "builder restarted mid-build".to_string(),
            };
            update_build_state(&state, build_id, failed.clone()).await;
            Json(serde_json::json!(failed)).into_response()
        }
        // A read anywhere reports a build past its deadline as failed, so
        // a client polling through any node sees it end (#2376).
        _ => Json(serde_json::json!(record.state_at(epoch_now_secs()))).into_response(),
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    // --- Persistent build-signer (JOB7 follow-up) ---

    /// A single-node leader council with a bootstrapped CA hierarchy, so it
    /// can sign workload/build CSRs. Returns the council and the wrapping IKM.
    async fn leader_with_security() -> Arc<crate::council::CouncilNode> {
        use crate::council::log_store::MemLogStore;
        use crate::council::network::{InMemoryRaftNetworkFactory, InMemoryRaftRouter};
        use crate::council::state_machine::CouncilStateMachine;
        use crate::council::types::{CouncilConfig, CouncilNodeInfo, RaftRequest};

        let wrapping_ikm = b"test-wrapping-material-32bytes!!";
        let router = InMemoryRaftRouter::new();
        let network = InMemoryRaftNetworkFactory::new(1, router.clone());
        let node = crate::council::node::CouncilNode::new(
            1,
            CouncilConfig::default(),
            network,
            MemLogStore::new(),
            CouncilStateMachine::new(),
            Some(*wrapping_ikm),
        )
        .await
        .unwrap();
        router.register(1, &node).await;
        let members = std::collections::BTreeMap::from([(
            1u64,
            CouncilNodeInfo::new("127.0.0.1:9001".parse().unwrap(), "node-1".to_string()),
        )]);
        node.initialize(members).await.unwrap();
        crate::council::wait_until_leading(&node).await;

        let hierarchy =
            crate::sesame::ca::generate_ca_hierarchy("test-cluster", wrapping_ikm).unwrap();
        let oidc_config = crate::sesame::oidc::generate_oidc_keypair(
            "https://test.reliaburger.dev",
            wrapping_ikm,
        )
        .unwrap();
        let security_state = crate::sesame::types::SecurityState {
            certificate_authorities: vec![
                crate::sesame::types::CertificateAuthority {
                    private_key_wrapped: None,
                    ..hierarchy.root.ca
                },
                hierarchy.node.ca,
                hierarchy.workload.ca,
                hierarchy.ingress.ca,
            ],
            age_keypairs: vec![],
            api_tokens: vec![],
            join_tokens: vec![],
            next_serial: 10,
            oidc_signing_config: Some(oidc_config),
            retiring_oidc_keys: Vec::new(),
            crl: crate::sesame::types::Crl::default(),
            secret_seals: std::collections::BTreeMap::new(),
            node_leaves: std::collections::BTreeMap::new(),
            pending_intermediates: Vec::new(),
        };
        node.write(RaftRequest::SecurityStateInit(Box::new(security_state)))
            .await
            .unwrap();
        Arc::new(node)
    }

    #[tokio::test]
    async fn two_builds_reuse_one_signing_identity() {
        let council = leader_with_security().await;
        let cache = tokio::sync::Mutex::new(HashMap::new());

        let first =
            get_or_provision_build_signer(&cache, &council, "test-cluster", "default", "node-1")
                .await
                .unwrap();
        let second =
            get_or_provision_build_signer(&cache, &council, "test-cluster", "default", "node-1")
                .await
                .unwrap();

        // Same identity, same key, same cert — not a fresh CSR each time.
        assert_eq!(first.spiffe_uri, second.spiffe_uri);
        assert_eq!(first.private_key_der, second.private_key_der);
        assert_eq!(first.cert_der, second.cert_der);
    }

    #[tokio::test]
    async fn cached_build_signers_are_replaced_before_or_after_expiry() {
        use crate::sesame::{ca, cert, types::CaRole};
        for seconds_remaining in [-3600, 60] {
            let council = leader_with_security().await;
            let cache = tokio::sync::Mutex::new(HashMap::new());
            let mut previous = get_or_provision_build_signer(
                &cache,
                &council,
                "test-cluster",
                "default",
                "node-1",
            )
            .await
            .unwrap();
            let security = council.security_state().await;
            let authority = security.active_ca(CaRole::Workload).unwrap();
            let (issuer_key, issuer_params) =
                ca::ca_signing_material(authority, council.wrapping_ikm().unwrap()).unwrap();
            let issuer = rcgen::Issuer::new(issuer_params, &issuer_key);
            let leaf_key = rcgen::KeyPair::from_der_and_sign_algo(
                &rustls::pki_types::PrivateKeyDer::try_from(previous.private_key_der.clone())
                    .unwrap(),
                &rcgen::PKCS_ECDSA_P256_SHA256,
            )
            .unwrap();
            let mut leaf = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
            leaf.subject_alt_names = vec![rcgen::SanType::URI(
                previous.spiffe_uri.to_uri().try_into().unwrap(),
            )];
            leaf.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::CodeSigning];
            leaf.not_before = time::OffsetDateTime::now_utc() - time::Duration::hours(2);
            leaf.not_after =
                time::OffsetDateTime::now_utc() + time::Duration::seconds(seconds_remaining);
            previous.cert_der = leaf.signed_by(&leaf_key, &issuer).unwrap().der().to_vec();
            let expired_der = previous.cert_der.clone();
            cache.lock().await.insert("default".into(), previous);
            let current = get_or_provision_build_signer(
                &cache,
                &council,
                "test-cluster",
                "default",
                "node-1",
            )
            .await
            .unwrap();
            assert_ne!(
                current.cert_der, expired_der,
                "expiring cached authority must be replaced ({seconds_remaining}s remaining)"
            );
            cert::check_validity(&current.cert_der).unwrap();
        }
    }

    #[tokio::test]
    async fn build_signer_leaf_carries_code_signing_and_the_expected_identity() {
        let council = leader_with_security().await;
        let cache = tokio::sync::Mutex::new(HashMap::new());
        let signer =
            get_or_provision_build_signer(&cache, &council, "test-cluster", "ci", "node-1")
                .await
                .unwrap();

        // The council stamped the code-signing EKU onto the leaf.
        crate::sesame::cert::check_code_signing_eku(&signer.cert_der).unwrap();
        // And the leaf certifies the build-signer identity we expect.
        let uri = build_signer_uri("test-cluster", "ci").to_uri();
        let sans = crate::sesame::cert::subject_uri_sans(&signer.cert_der).unwrap();
        assert!(
            sans.contains(&uri),
            "leaf SANs {sans:?} should include {uri}"
        );
    }

    #[tokio::test]
    async fn provisioning_a_signer_fails_when_the_council_has_no_workload_ca() {
        use crate::council::log_store::MemLogStore;
        use crate::council::network::{InMemoryRaftNetworkFactory, InMemoryRaftRouter};
        use crate::council::state_machine::CouncilStateMachine;
        use crate::council::types::{CouncilConfig, CouncilNodeInfo};

        // A leader with NO bootstrapped CA hierarchy: it cannot sign a
        // code-signing CSR, so no trusted signer can be provisioned. Under
        // require_signatures the caller turns this into a build failure.
        let router = InMemoryRaftRouter::new();
        let network = InMemoryRaftNetworkFactory::new(1, router.clone());
        let node = crate::council::node::CouncilNode::new(
            1,
            CouncilConfig::default(),
            network,
            MemLogStore::new(),
            CouncilStateMachine::new(),
            Some(*b"test-wrapping-material-32bytes!!"),
        )
        .await
        .unwrap();
        router.register(1, &node).await;
        let members = std::collections::BTreeMap::from([(
            1u64,
            CouncilNodeInfo::new("127.0.0.1:9002".parse().unwrap(), "node-1".to_string()),
        )]);
        node.initialize(members).await.unwrap();
        crate::council::wait_until_leading(&node).await;
        let council = Arc::new(node);

        let cache = tokio::sync::Mutex::new(HashMap::new());
        let result =
            get_or_provision_build_signer(&cache, &council, "test-cluster", "default", "node-1")
                .await;
        assert!(
            result.is_err(),
            "a signer must not be provisioned without a Workload CA: {result:?}"
        );
    }

    #[tokio::test]
    async fn build_sign_then_deploy_verify_round_trips() {
        // The whole point: a signature this signer produces must pass the
        // deploy-time check enforcement runs (verify_image_signature path).
        let council = leader_with_security().await;
        let cache = tokio::sync::Mutex::new(HashMap::new());
        let signer =
            get_or_provision_build_signer(&cache, &council, "test-cluster", "default", "node-1")
                .await
                .unwrap();

        let digest = crate::pickle::types::Digest::from_sha256_hex(
            "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789",
        );
        let signature = crate::pickle::signing::create_keyless_signature(
            &digest,
            &signer.cert_der,
            &signer.private_key_der,
            std::slice::from_ref(&signer.workload_ca_cert_der),
            "reliaburger-council",
            &signer.spiffe_uri.to_uri(),
        )
        .unwrap();

        // Verify under the deploy-time trust policy and the cluster root CA.
        crate::pickle::signing::verify_signature(
            &signature,
            &digest,
            &crate::config::node::TrustPolicySection {
                require_signatures: true,
                keys: vec![],
                ..Default::default()
            },
            std::slice::from_ref(&signer.root_ca_cert_der),
            None,
        )
        .unwrap();
    }

    fn running_record(name: &str) -> BuildRecord {
        BuildRecord {
            name: name.to_string(),
            runner_node: Some("n1".to_string()),
            state: BuildState::Running,
            created_at_epoch_secs: 1_000_000,
            repository: None,
        }
    }

    #[test]
    fn build_request_rejects_unknown_fields() {
        // A smuggled registry destination (JOB2) fails to deserialise.
        let body = r#"{
            "name": "app",
            "context_digest": "sha256:abc",
            "registry_port": 5050,
            "spec": { "context": ".", "destination": "pickle://app:v1" }
        }"#;
        assert!(serde_json::from_str::<BuildSubmitRequest>(body).is_err());
    }

    #[test]
    fn scoped_dir_removes_itself_on_drop() {
        let scratch = tempfile::tempdir().unwrap();
        let base = scratch.path().join("reliaburger-build-test");
        let path = {
            let dir = ScopedDir::new(&base, 42).unwrap();
            let path = dir.path().to_path_buf();
            assert!(path.is_dir());
            path
        };
        assert!(!path.exists(), "ScopedDir should delete itself on drop");
    }

    /// #1871: dropping a build directory in async code mustn't stall the
    /// worker it runs on while thousands of files are deleted, so the
    /// delete goes to the blocking pool. The check is structural, not a
    /// stopwatch (#1978): with the pool's only thread held, a delete sent
    /// there can't have happened by the end of the first poll, while an
    /// inline one has, whatever the tree's size or the disk's speed.
    #[test]
    fn dropping_a_scoped_dir_in_async_code_never_blocks_the_runtime() {
        let scratch = tempfile::tempdir().unwrap();
        let base = scratch.path().join("reliaburger-build-test");
        let dir = ScopedDir::new(&base, 1871).unwrap();
        let path = dir.path().to_path_buf();
        let sub = path.join("layer");
        std::fs::create_dir(&sub).unwrap();
        for f in 0..10 {
            std::fs::write(sub.join(format!("f{f}")), b"x").unwrap();
        }

        let deleted = crate::off_runtime::assert_runs_on_blocking_pool(async move {
            drop(dir);
            for _ in 0..3000 {
                if !path.exists() {
                    return true;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            false
        });
        assert!(deleted, "the dropped build directory was never deleted");
    }

    /// #3151: the shared base under `$TMPDIR` goes with the last build, so
    /// a node that has built something keeps no empty directory behind.
    #[test]
    fn the_last_scoped_dir_removes_its_base_on_drop() {
        let scratch = tempfile::tempdir().unwrap();
        let base = scratch.path().join("reliaburger-build-test");
        drop(ScopedDir::new(&base, 3151).unwrap());
        assert!(!base.exists(), "the empty base was left behind");
    }

    #[test]
    fn a_scoped_dir_keeps_the_base_while_another_build_uses_it() {
        let scratch = tempfile::tempdir().unwrap();
        let base = scratch.path().join("reliaburger-build-test");
        let first = ScopedDir::new(&base, 1).unwrap();
        let second = ScopedDir::new(&base, 2).unwrap();
        drop(first);
        assert!(second.path().is_dir(), "a running build lost its directory");
        drop(second);
        assert!(!base.exists());
    }

    #[test]
    fn scoped_dir_gives_concurrent_builds_distinct_paths() {
        let scratch = tempfile::tempdir().unwrap();
        let base = scratch.path().join("reliaburger-build-test");
        let a = ScopedDir::new(&base, 7).unwrap();
        let b = ScopedDir::new(&base, 7).unwrap();
        assert_ne!(a.path(), b.path(), "same build id must not share a dir");
    }

    /// What a build whose `buildah` is this shell script reports.
    #[cfg(unix)]
    async fn failure_of(script: &str) -> String {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let shim = dir.path().join("buildah");
        std::fs::write(&shim, format!("#!/bin/sh\n{script}\n")).unwrap();
        std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();
        let spec = toml::from_str("context = \".\"\ndestination = \"pickle://web:v1\"").unwrap();
        let digest = format!("sha256:{}", "a".repeat(64));
        let mut job = crate::pickle::build::execute_build(&spec, &digest, None).unwrap();
        job.build_cmd[0] = shim.to_string_lossy().into_owned();
        run_buildah_stages(
            &job,
            dir.path(),
            &dir.path().join("oci"),
            &BuildSettings::with_timeout(30),
        )
        .await
        .unwrap_err()
    }

    /// A compiler prints its errors on stdout as often as on stderr, and
    /// Buildah says which step failed on stderr, last. The report keeps
    /// both, in the order they were printed (#3377).
    #[cfg(unix)]
    #[tokio::test]
    async fn a_failed_build_reports_the_end_of_both_streams_in_order() {
        let reason = failure_of(
            "echo 'STEP 2/2: RUN tsc'; echo 'warning: old config' >&2; \
             echo 'page.ts: type error'; echo 'Error: building at STEP \"RUN tsc\"' >&2; exit 1",
        )
        .await;
        assert_eq!(
            reason,
            "buildah build failed (exit status: 1):\nSTEP 2/2: RUN tsc\nwarning: old config\npage.ts: type error\n\
             Error: building at STEP \"RUN tsc\""
        );
    }

    /// Nobody can delete a line from the node's log, and it isn't separated
    /// by namespace, so what a build printed stays out of it (#3377).
    #[cfg(unix)]
    #[tokio::test]
    async fn a_failed_build_leaves_its_output_out_of_the_nodes_log() {
        let reason = failure_of("echo token=hunter2; echo oops >&2; exit 3").await;
        assert!(reason.contains("token=hunter2\noops"), "{reason}");
        assert_eq!(
            failure_log_line(7, "web", &reason),
            "bun: build 7 (web) failed: buildah build failed (exit status: 3); \
             the build's status has the output"
        );
        assert_eq!(
            failure_log_line(7, "web", "context read failed: reset"),
            "bun: build 7 (web) failed: context read failed: reset"
        );
    }

    /// The reason is kept in the council with the build, so a build that
    /// prints a lot can't make it big.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_failed_build_keeps_only_the_last_lines() {
        let reason =
            failure_of("i=0; while [ $i -lt 500 ]; do i=$((i+1)); echo line $i; done; exit 1")
                .await;
        let lines: Vec<&str> = reason.lines().skip(1).collect();
        assert_eq!(lines.len(), FAILURE_LINES);
        assert_eq!(lines.last(), Some(&"line 500"));
        assert_eq!(lines.first(), Some(&"line 461"), "{reason}");

        let long =
            failure_of("head -c 300000 /dev/zero | tr '\\0' x; echo; echo the end; exit 1").await;
        assert!(long.len() <= FAILURE_BYTES + 100, "{}", long.len());
        assert!(long.ends_with("x\nthe end"), "{}", &long[long.len() - 40..]);
    }

    /// JOB6: a Buildah run that outlives its timeout is killed along with
    /// its children. A shell shim backgrounds a long `sleep` (a
    /// grandchild), records its pid, and waits; after `run_bounded`
    /// times out, that grandchild must be gone — proving the whole
    /// process group was signalled, not just the direct child.
    ///
    /// The check needs the shim to record the grandchild's pid before the
    /// timeout fires. Under load `sh` can take longer to start than a short
    /// timeout, and then the group kill stops it before it writes the pid
    /// (#2347). So an attempt that times out before the pid is recorded is
    /// retried with double the timeout (at most 8 s), until a 25 s deadline;
    /// with the 15 s wait for the kill, the worst case stays under
    /// nextest's 60 s.
    #[cfg(unix)]
    #[tokio::test]
    async fn run_bounded_kills_the_whole_process_group_on_timeout() {
        use std::time::{Duration, Instant};

        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("grandchild.pid");
        let script = format!("sleep 300 & echo $! > {}; wait", pidfile.display());
        let args = vec!["-c".to_string(), script];

        let record_deadline = Instant::now() + Duration::from_secs(25);
        let mut timeout = Duration::from_millis(300);
        let pid = loop {
            let _ = std::fs::remove_file(&pidfile);
            let result = run_bounded("sh", &args, dir.path(), timeout).await;
            assert!(matches!(result, Err(BoundedError::Timeout)));

            // Once `run_bounded` returns, the shim has been SIGKILLed: the
            // pidfile holds the grandchild's pid now or never will.
            if let Ok(text) = std::fs::read_to_string(&pidfile)
                && let Ok(pid) = text.trim().parse::<i32>()
            {
                break pid;
            }
            assert!(
                Instant::now() < record_deadline,
                "shim never recorded its child pid, last timeout {timeout:?}"
            );
            timeout = (timeout * 2).min(Duration::from_secs(8));
        };

        use nix::sys::signal::{Signal, kill};
        use nix::unistd::Pid;
        // Poll until the grandchild is gone (reaped after the group kill).
        // `kill` with `None` sends no signal, only an existence check.
        let gone_deadline = Instant::now() + Duration::from_secs(15);
        let mut gone = false;
        while Instant::now() < gone_deadline {
            if kill(Pid::from_raw(pid), None).is_err() {
                gone = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        if !gone {
            let _ = kill(Pid::from_raw(-pid), Signal::SIGKILL);
        }
        assert!(gone, "grandchild sleep survived the process-group kill");
    }

    /// One group kill can miss a process that a member was forking at that
    /// moment, which then outlives the timeout (the gap #461 closed in
    /// `lettuce::subprocess`), and a single kill also let `run_bounded`
    /// return while the group's members were still alive (#2347). When it
    /// returns after a timeout, nothing may be left in the child's group.
    #[cfg(unix)]
    #[tokio::test]
    async fn no_member_of_the_group_is_left_when_a_timed_out_run_returns() {
        use nix::errno::Errno;
        use nix::sys::signal::{Signal, killpg};
        use nix::unistd::Pid;
        use std::time::{Duration, Instant};

        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("leader.pid");
        // Record the shell's own pid (the group id) under a temp name and
        // move it into place, so a reader never sees it half-written; then
        // keep forking subshells that each start a sleeper, so the group
        // changes while it is being killed.
        let script = format!(
            "echo $$ > {p}.tmp && mv {p}.tmp {p}; while :; do (sleep 300 &); sleep 0.005; done",
            p = pidfile.display()
        );
        let args = vec!["-c".to_string(), script];

        // As above, retry with a longer timeout if the shell was killed
        // before it recorded its pid.
        let record_deadline = Instant::now() + Duration::from_secs(25);
        let mut timeout = Duration::from_millis(300);
        let group = loop {
            let _ = std::fs::remove_file(&pidfile);
            let result = run_bounded("sh", &args, dir.path(), timeout).await;
            assert!(matches!(result, Err(BoundedError::Timeout)));
            if let Ok(text) = std::fs::read_to_string(&pidfile)
                && let Ok(pid) = text.trim().parse::<i32>()
            {
                break Pid::from_raw(pid);
            }
            assert!(
                Instant::now() < record_deadline,
                "the shell never recorded its pid, last timeout {timeout:?}"
            );
            timeout = (timeout * 2).min(Duration::from_secs(8));
        };

        let probe = killpg(group, None);
        if probe != Err(Errno::ESRCH) {
            let _ = killpg(group, Signal::SIGKILL);
        }
        assert_eq!(
            probe,
            Err(Errno::ESRCH),
            "the timed-out child's process group still has members"
        );
    }

    #[test]
    fn registry_tracks_lifecycle() {
        let mut registry = BuildRegistry::default();
        let id = registry.register(running_record("myapp"));
        assert!(matches!(
            registry.get(id).map(|r| r.state),
            Some(BuildState::Running)
        ));

        registry.set_state(
            id,
            BuildState::Completed {
                image: "myapp:v1".to_string(),
            },
        );
        assert!(matches!(
            registry.get(id).map(|r| r.state),
            Some(BuildState::Completed { .. })
        ));
        assert!(registry.get(id + 1).is_none());
    }

    #[test]
    fn build_state_serialises_with_status_tag() {
        let json = serde_json::to_value(BuildState::Completed {
            image: "myapp:v1".to_string(),
        })
        .unwrap();
        assert_eq!(json["status"], "completed");
        assert_eq!(json["image"], "myapp:v1");
    }

    #[test]
    fn durable_state_allocates_monotonic_ids() {
        let mut state = BuildDurableState::default();
        let a = state.register(running_record("a"));
        let b = state.register(running_record("b"));
        assert_eq!(a, 1);
        assert_eq!(b, 2);
        assert_eq!(state.next_build_id, 3);
    }

    #[test]
    fn durable_state_validates_transitions() {
        let mut state = BuildDurableState::default();
        let id = state.register(running_record("a"));

        // Running → Completed is fine.
        state
            .update(
                id,
                BuildState::Completed {
                    image: "a:v1".to_string(),
                },
            )
            .unwrap();
        // A duplicate terminal report of the same kind is idempotent.
        state
            .update(
                id,
                BuildState::Completed {
                    image: "a:v1".to_string(),
                },
            )
            .unwrap();
        // Completed → Failed is a forged/conflicting transition.
        let err = state
            .update(
                id,
                BuildState::Failed {
                    reason: "nope".to_string(),
                },
            )
            .unwrap_err();
        assert!(matches!(err, BuildUpdateError::IllegalTransition { .. }));
        // Unknown ids are an error, never a silent no-op.
        let err = state.update(999, BuildState::Running).unwrap_err();
        assert_eq!(err, BuildUpdateError::UnknownBuild { build_id: 999 });
    }

    #[test]
    fn delegated_records_reject_updates() {
        let mut state = BuildDurableState::default();
        let id = state.register(BuildRecord {
            name: "a".to_string(),
            runner_node: None,
            state: BuildState::Delegated {
                url: "http://10.0.0.2:9117".to_string(),
                remote_id: 4,
            },
            created_at_epoch_secs: 1_000_000,
            repository: None,
        });
        let err = state
            .update(
                id,
                BuildState::Completed {
                    image: "a:v1".to_string(),
                },
            )
            .unwrap_err();
        assert!(matches!(err, BuildUpdateError::IllegalTransition { .. }));
    }

    #[test]
    fn registration_prunes_old_terminal_builds() {
        let mut state = BuildDurableState::default();
        let mut done = running_record("old");
        done.state = BuildState::Failed {
            reason: "old".to_string(),
        };
        done.created_at_epoch_secs = 1_000;
        let old_id = state.register(done);

        let mut in_flight = running_record("running");
        in_flight.created_at_epoch_secs = 1_000;
        let running_id = state.register(in_flight);

        let mut fresh = running_record("fresh");
        fresh.created_at_epoch_secs = 1_000 + TERMINAL_BUILD_RETENTION_SECS + 1;
        let fresh_id = state.register(fresh);

        assert!(state.get(old_id).is_none(), "terminal build pruned");
        assert!(state.get(running_id).is_some(), "in-flight build kept");
        assert!(state.get(fresh_id).is_some());
        assert_eq!(state.next_build_id, fresh_id + 1);
    }

    /// A build whose runner never reports (a lost node, a final write that
    /// missed Raft) stays `Running` only until its deadline (#2376). The
    /// next registration fails it, so it ages out like any terminal build.
    #[test]
    fn a_build_running_past_its_deadline_is_failed_and_pruned() {
        let mut state = BuildDurableState::default();
        let mut lost = running_record("lost");
        lost.created_at_epoch_secs = 0;
        let lost_id = state.register(lost);

        let week = 7 * 24 * 3600;
        let mut within = running_record("within");
        within.created_at_epoch_secs = week - 3600;
        let within_id = state.register(within);

        let mut later = running_record("later");
        later.created_at_epoch_secs = week;
        state.register(later);

        assert!(
            state
                .get(lost_id)
                .is_none_or(|record| matches!(record.state, BuildState::Failed { .. })),
            "a build a week past its start still says {:?}",
            state.get(lost_id).map(|record| &record.state)
        );
        assert_eq!(
            state.get(within_id).map(|record| &record.state),
            Some(&BuildState::Running),
            "a build an hour old keeps running"
        );
    }

    /// A Buildah that hangs can't hold the request that asked about it.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_hanging_buildah_is_given_up_on() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        let program = directory.path().join("buildah");
        std::fs::write(&program, "#!/bin/sh\nexec sleep 30\n").unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let started = std::time::Instant::now();
        let answer = probe_buildah(&program, std::time::Duration::from_millis(200)).await;
        assert_eq!(answer, None);
        assert!(started.elapsed() < std::time::Duration::from_secs(15));
        let missing = directory.path().join("gone");
        assert_eq!(
            probe_buildah(&missing, BUILDAH_PROBE_TIMEOUT).await,
            Some(false)
        );
    }

    #[tokio::test]
    async fn a_fresh_buildah_answer_is_reused_and_an_old_one_is_not() {
        let last = LastAnswer::new(None);
        assert_eq!(last_answer_or(&last, async { None }).await, None);
        let answer = last_answer_or(&last, async { Some(true) }).await;
        assert_eq!(answer, None, "the last answer stands, a timeout included");
        let ttl = std::time::Duration::from_millis(CAPABILITY_TTL_MILLIS);
        let old = std::time::Instant::now().checked_sub(ttl).unwrap();
        *last.lock().await = Some((old, None));
        let answer = last_answer_or(&last, async { Some(true) }).await;
        assert_eq!(answer, Some(true));
    }

    #[test]
    fn peer_builder_selection_prefers_capable_non_self() {
        let builder = crate::meat::NodeId("builder".to_string());
        let plain = crate::meat::NodeId("plain".to_string());
        let can_build = |node: &str| node == "builder";

        let members = vec![
            super::super::api::NodeMembershipInfo {
                node_id: plain,
                address: std::net::SocketAddr::from(([10, 0, 0, 1], 9117)),
                api_advertised: true,
                jobs: None,
                ingress: None,
            },
            super::super::api::NodeMembershipInfo {
                node_id: builder.clone(),
                address: std::net::SocketAddr::from(([10, 0, 0, 2], 9117)),
                api_advertised: true,
                jobs: None,
                ingress: None,
            },
        ];

        let http = crate::cluster::ClusterHttp::plaintext();
        let builders = find_peer_builders(&members, can_build, Some("plain"), &http, 5050);
        assert_eq!(
            builders,
            vec![PeerBuilder {
                api_url: "http://10.0.0.2:9117".to_string(),
                // The registry address is membership host + this node's
                // configured registry port — never request data (D18).
                registry_address: "10.0.0.2:5050".to_string(),
            }]
        );

        // The capable node itself is excluded — "peer" means peer.
        let builders = find_peer_builders(&members, can_build, Some("builder"), &http, 5050);
        assert!(builders.is_empty());
    }

    // The refusal only comes when no node has Buildah, which since #2144
    // includes appliances: they ship it. So it mustn't blame the appliance,
    // and it has to say why and name the two ways out.
    #[test]
    fn a_cluster_with_no_builder_names_the_ways_out() {
        let message = no_builder_error(&[]);
        assert!(message.starts_with("no builder available: "), "{message}");
        assert!(message.contains("Buildah"), "{message}");
        assert!(!message.contains("never"), "{message}");
        // Build elsewhere and push into Pickle...
        assert!(message.contains("docker push <node>:5050/"), "{message}");
        assert!(message.contains("`relish manual images`"), "{message}");
        // ...or bring a node that can build, which an appliance is.
        assert!(
            message.contains("add a node with Buildah (an appliance, or a Linux node"),
            "{message}"
        );
    }

    #[test]
    fn the_manual_section_the_refusal_names_is_there() {
        use crate::relish::manual::{assets, find_chapter};
        let chapters = assets::chapters();
        let chapter = &chapters[find_chapter(&chapters, "images").unwrap()];
        assert!(
            chapter
                .markdown
                .contains("## Pushing with docker, podman, skopeo or crane"),
            "{}",
            chapter.file
        );
        let message = no_builder_error(&["node-2"]);
        assert!(message.contains("under Pushing with docker, podman, skopeo or crane"));
        // relish prints the body as it comes, JSON and all, where a double
        // quote would show escaped.
        assert!(!message.contains('"'), "{message}");
    }
}
