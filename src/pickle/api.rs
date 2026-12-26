//! OCI Distribution API handlers for Pickle.
//!
//! Implements the subset of the OCI Distribution Spec needed for
//! `docker push` and `docker pull`: blob uploads, manifest push/pull,
//! and tag listing.

use std::sync::Arc;

use axum::Router;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Json, Response};
use axum::routing::get;
use futures_util::StreamExt;
use serde::Deserialize;
use tokio::sync::RwLock;

use super::lease::{RegistryWriteAccess, RepositoryReadGuard};
use super::registry_auth::{QuotaConfig, RepositoryAccess, UploadSessions, WriteDenied};
use super::store::{BlobStore, compute_sha256};
use super::types::{Digest, ImageManifest, LayerDescriptor, ManifestCatalog, ManifestCommit};
use crate::sesame::auth::AuthState;

/// Maximum bytes streamed by a single blob request. Larger layers use PATCH chunks.
const MAX_REQUEST_BYTES: usize = 512 * 1024 * 1024;
/// Manifests are small JSON documents, independently bounded from image layers.
const MAX_MANIFEST_BYTES: usize = 4 * 1024 * 1024;
/// Admission bounds open writers and the small buffers retained by each stream.
const MAX_CONCURRENT_WRITES: usize = 4;
/// Slots for the internal storage routes (`/copies/`, `/replicas/`), kept
/// apart so a heal copy, which can hold its request for `REPLICA_TIMEOUT`,
/// never takes a client's slot (#2466).
const MAX_CONCURRENT_INTERNAL_WRITES: usize = 4;
/// How long a write over that limit waits for a slot before a 429. At least
/// as long as a slot can be held, a body upload of up to `UPLOAD_TIMEOUT`,
/// plus a minute to verify and store it: docker pushes layers in parallel and
/// never retries a 429, so a layer queued behind four slow ones must outlast
/// them (#2466).
const WRITE_ADMISSION_WAIT: std::time::Duration =
    std::time::Duration::from_secs(UPLOAD_TIMEOUT.as_secs() + 60);
/// Longest a single upload or manifest request may take to arrive.
const UPLOAD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);

/// Shared state for Pickle API handlers.
#[derive(Clone)]
pub struct PickleState {
    pub store: Arc<BlobStore>,
    pub catalog: Arc<RwLock<ManifestCatalog>>,
    /// This node's raft id, recorded as the holder on pushes. Derived
    /// from the node name even in single-node mode — never a made-up
    /// constant.
    pub node_raft_id: u64,
    /// Council handle for proposing catalog changes to Raft (cluster
    /// council members only; `None` single-node).
    pub council: Option<Arc<crate::council::CouncilNode>>,
    /// Present on every clustered node, including workers without a council.
    pub forwarder: Option<super::authority::RegistryForwarder>,
    /// Standalone lease authority, shared with the agent API and lease reaper.
    pub test_leases: crate::testkit::lease::LocalLeaseStore,
    /// Shared writer exclusion for lease-owned repository retirement.
    pub repository_writers: super::lease::RepositoryWriters,
    /// Where to persist the catalog after each mutation, so image
    /// metadata survives restarts. `None` disables persistence (tests).
    pub persist_path: Option<std::path::PathBuf>,
    /// Authentication for registry *writes* (REG4). Reuses the cluster's
    /// token store + service token — the same material the agent API uses.
    /// `None` disables the auth gate (single-node/tests): writes are open.
    pub auth: Option<AuthState>,
    /// Whether registry *reads* also need a principal (O1).
    ///
    /// False on the loopback default, where an open read is the point: a
    /// local `docker pull` and the node's own fetches shouldn't need a token.
    /// True once the registry is published on a routable address, where an
    /// open read hands every image in the cluster — including `cache/` copies
    /// of credentialed private upstreams — to anyone who can reach the port.
    pub require_read_auth: bool,
    /// Whether an empty token store may accept writes before the first user
    /// token exists. This is only safe for a loopback-only standalone registry.
    pub allow_unauthenticated_bootstrap: bool,
    /// Storage quotas (REG4). Default is unlimited.
    pub quota: QuotaConfig,
    /// Chunked upload-session tracking for TTL expiry (REG8).
    pub sessions: UploadSessions,
}

impl PickleState {
    /// Extract the Bearer token from an axum request's headers, if any.
    fn bearer(headers: &HeaderMap) -> Option<String> {
        headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .map(str::to_string)
    }

    /// Authenticate a writer of `repository`, hold it to its token scope, and
    /// preserve the identity used for upload ownership.
    /// `None` means anonymous standalone mode; errors carry the HTTP refusal.
    // `Response` is large but it IS the HTTP reply to send on failure —
    // boxing it would tax every call site for a value that lives one frame.
    #[allow(clippy::result_large_err)]
    async fn authorise_write(
        &self,
        headers: &HeaderMap,
        repository: &str,
        access: RepositoryAccess,
    ) -> Result<Option<crate::sesame::auth::AuthContext>, Response> {
        let Some(auth) = &self.auth else {
            return Ok(None);
        };
        let bearer = Self::bearer(headers);
        match super::registry_auth::authenticate_writer(
            auth,
            bearer.as_deref(),
            self.allow_unauthenticated_bootstrap,
        )
        .await
        {
            Ok(principal) => {
                scope_refusal(principal.as_ref(), repository, access)?;
                self.permission_refusal(principal.as_ref(), repository, access)
                    .await?;
                Ok(principal)
            }
            Err(WriteDenied::Unauthenticated) => Err(oci_error(
                StatusCode::UNAUTHORIZED,
                "UNAUTHORIZED",
                "registry write requires authentication".to_string(),
            )),
            Err(WriteDenied::Forbidden) => Err(oci_error(
                StatusCode::FORBIDDEN,
                "DENIED",
                "insufficient permissions to push to the registry".to_string(),
            )),
        }
    }

    /// The 403 for a writer whose `[permission]` block doesn't grant
    /// `deploy` on `repository` (#2398). The block comes from this node's
    /// replica of the desired state, or from the leader's view on a node
    /// with no Raft seat (#2538); only the writer's own entry is copied
    /// out. Without a council handle (a standalone registry) there are no
    /// blocks to apply.
    // `Response` is large but it IS the HTTP reply to send on failure.
    #[allow(clippy::result_large_err)]
    async fn permission_refusal(
        &self,
        principal: Option<&crate::sesame::auth::AuthContext>,
        repository: &str,
        access: RepositoryAccess,
    ) -> Result<(), Response> {
        let (Some(principal), Some(council)) = (principal, &self.council) else {
            return Ok(());
        };
        if access == RepositoryAccess::Read
            || principal.token_name == crate::sesame::auth::SYSTEM_PRINCIPAL
        {
            return Ok(());
        }
        let name = principal.token_name.clone();
        let block = council.permission(&name).await;
        let permissions = block.map(|spec| (name, spec)).into_iter().collect();
        super::registry_auth::check_repository_permission(
            Some(principal),
            repository,
            access,
            &permissions,
        )
        .map_err(|denied| oci_error(StatusCode::FORBIDDEN, "DENIED", denied.to_string()))
    }

    #[allow(clippy::result_large_err)]
    async fn authorise_repository(
        &self,
        name: &str,
        headers: &HeaderMap,
        principal: Option<&crate::sesame::auth::AuthContext>,
    ) -> Result<RegistryWriteAccess, Response> {
        if self.quota.total_bytes != 0 {
            self.store
                .configure_storage_limit(self.quota.total_bytes)
                .await
                .map_err(registry_write_error)?;
        }
        let lease = headers
            .get("x-reliaburger-test-lease")
            .map(|value| value.to_str())
            .transpose()
            .map_err(|_| {
                registry_write_error(super::types::PickleError::LeaseDenied(
                    "invalid lease header".into(),
                ))
            })?;
        let owner = principal.map(|p| p.principal_id.as_str());
        let internal = owner == Some(crate::sesame::auth::SYSTEM_PRINCIPAL);
        self.admit_repository_write(name, lease, owner, internal)
            .await
            .map_err(registry_write_error)
    }

    /// Authorise a registry read (O1). A no-op unless the registry is bound
    /// somewhere a stranger could reach it, and then the reader's principal,
    /// for the caller to hold to its token scope.
    ///
    /// Where reads are open (loopback) there is no principal and no scope to
    /// apply: a scoped token could simply be left off the request.
    // `Response` is large but it IS the HTTP reply to send on failure —
    // boxing it would tax every call site for a value that lives one frame.
    #[allow(clippy::result_large_err)]
    async fn authorise_read(
        &self,
        headers: &HeaderMap,
    ) -> Result<Option<crate::sesame::auth::AuthContext>, Response> {
        if !self.require_read_auth {
            return Ok(None);
        }
        let Some(auth) = &self.auth else {
            return Ok(None);
        };
        let bearer = Self::bearer(headers);
        match super::registry_auth::authorise_read(auth, bearer.as_deref()).await {
            Ok(principal) => Ok(Some(principal)),
            Err(_) => Err(oci_error(
                StatusCode::UNAUTHORIZED,
                "UNAUTHORIZED",
                "registry read requires authentication on a non-loopback bind".to_string(),
            )),
        }
    }
}

/// The 403 for a principal whose token scope doesn't cover `repository`.
// `Response` is large but it IS the HTTP reply to send on failure.
#[allow(clippy::result_large_err)]
fn scope_refusal(
    principal: Option<&crate::sesame::auth::AuthContext>,
    repository: &str,
    access: RepositoryAccess,
) -> Result<(), Response> {
    super::registry_auth::check_repository_scope(principal, repository, access)
        .map_err(|denied| oci_error(StatusCode::FORBIDDEN, "DENIED", denied.to_string()))
}

/// Hash-and-store a blob off the async runtime (REG4).
///
/// `write_blob` re-hashes the whole blob to verify the digest — CPU-bound
/// work that must not run on a Tokio worker, or a large push stalls the
/// executor. `spawn_blocking` moves it to the blocking pool; the `move`
/// closure takes ownership of the bytes so nothing is borrowed across the
/// `.await`.
async fn store_blob_off_runtime(
    state: &PickleState,
    data: Vec<u8>,
    digest: Digest,
    writer: Option<RepositoryReadGuard>,
) -> Result<(), super::types::PickleError> {
    let store = Arc::clone(&state.store);
    tokio::task::spawn_blocking(move || {
        let _writer = writer;
        store.write_blob(&data, &digest)
    })
    .await
    .map_err(|e| super::types::PickleError::CatalogPersist(format!("hash task failed: {e}")))?
}

impl PickleState {
    /// A current repository view. Clustered workers and followers query the leader;
    /// unavailable authority is an error, never an empty registry or cache miss.
    pub async fn catalog_snapshot(
        &self,
        repository: &str,
    ) -> Result<ManifestCatalog, super::types::PickleError> {
        match self
            .registry_query(super::authority::RegistryQuery::Repository {
                repository: repository.into(),
            })
            .await?
        {
            super::authority::RegistryQueryResponse::Repository(catalog) => Ok(*catalog),
            _ => Err(super::types::PickleError::ReplicationFailed(
                "invalid registry catalogue response".into(),
            )),
        }
    }
}

/// Persist local ownership before publication. The blocking task owns the write
/// guard through persistence, even when the HTTP caller is cancelled.
pub(crate) async fn record_commit(
    state: &PickleState,
    manifest: ImageManifest,
    tag: String,
) -> Result<(), super::types::PickleError> {
    record_commit_with_access(state, manifest, tag, &RegistryWriteAccess::default()).await
}

async fn record_commit_with_access(
    state: &PickleState,
    manifest: ImageManifest,
    tag: String,
    access: &RegistryWriteAccess,
) -> Result<(), super::types::PickleError> {
    let state = state.clone();
    let access = access.clone();
    tokio::spawn(async move { record_commit_owned(&state, manifest, tag, &access).await })
        .await
        .map_err(|error| {
            super::types::PickleError::CatalogPersist(format!(
                "manifest publication task failed: {error}"
            ))
        })?
}

async fn record_commit_owned(
    state: &PickleState,
    manifest: ImageManifest,
    tag: String,
    access: &RegistryWriteAccess,
) -> Result<(), super::types::PickleError> {
    use super::types::PickleError;
    if super::lease::is_test_repository(&manifest.repository) != access.lease_id.is_some() {
        return Err(PickleError::LeaseDenied(
            "manifest requires matching repository lease admission".into(),
        ));
    }
    let mut commit = ManifestCommit {
        observed_gc_generation: 0,
        manifest,
        tag,
        holder_nodes: std::collections::BTreeSet::from([state.node_raft_id]),
    };
    let local_operation = if state.council.is_none() && state.forwarder.is_none() {
        if let Some(lease_id) = &access.lease_id {
            Some(
                state
                    .test_leases
                    .begin_registry_commit(
                        lease_id,
                        &commit,
                        crate::testkit::lease::now_unix_millis(),
                    )
                    .await
                    .map_err(|e| PickleError::LeaseDenied(e.to_string()))?,
            )
        } else {
            None
        }
    } else {
        None
    };
    let transaction_writer = access.guard.clone();
    let lease_id = access.lease_id.clone();
    let mut catalog = Arc::clone(&state.catalog).write_owned().await;
    commit.observed_gc_generation = state.registry_gc_generation().await?;
    let store = Arc::clone(&state.store);
    let persist = state.persist_path.clone();
    let local_commit = commit.clone();
    // The blocking task hands back the write guard, held through the proposal,
    // and the catalogue as it was before this publication for rollback.
    let (mut catalog, previous) = tokio::task::spawn_blocking(move || {
        let _writer = transaction_writer;
        let _operation = local_operation;
        if let Some(lease_id) = lease_id
            && catalog
                .repository_owners
                .get(&local_commit.manifest.repository)
                != Some(&lease_id)
        {
            return Err(PickleError::LeaseDenied(
                "local repository generation changed".into(),
            ));
        }
        // GC uses this same guard through physical deletion. A blob validated
        // before waiting for the guard may have been collected in the meantime.
        for digest in local_commit.manifest.referenced_digests() {
            if !store.has_blob(digest) {
                return Err(PickleError::MissingLayer(digest.clone()));
            }
        }
        // One copy, kept for rollback; the guarded catalogue changes in
        // place, and goes back to that copy if it can't be persisted (#2427).
        let previous = catalog.clone();
        catalog.apply_manifest_commit(&local_commit);
        if let Some(path) = &persist
            && let Err(error) = catalog.persist_to(path)
        {
            *catalog = previous;
            return Err(error);
        }
        Ok((catalog, previous))
    })
    .await
    .map_err(|error| PickleError::CatalogPersist(error.to_string()))??;

    let mutation = match &access.lease_id {
        Some(lease_id) => super::authority::RegistryMutation::LeasedManifest {
            lease_id: lease_id.clone(),
            commit: Box::new(commit),
        },
        None => super::authority::RegistryMutation::Manifest(Box::new(commit)),
    };
    // Only an explicit council answer proves the publication didn't commit.
    // A timeout or transport failure is uncertain, so local state stays for a
    // retry to settle.
    let refusal = match state.propose(mutation).await {
        Ok(
            None
            | Some(
                crate::council::CouncilResponse::Ok
                | crate::council::CouncilResponse::Applied { .. },
            ),
        ) => return Ok(()),
        Ok(Some(
            response @ (crate::council::CouncilResponse::Refused { .. }
            | crate::council::CouncilResponse::RegistryPublicationStale),
        )) => response,
        // The forwarder decodes a leader's 409 refusal into `LeaseDenied`.
        Err(PickleError::LeaseDenied(reason)) => {
            crate::council::CouncilResponse::Refused { reason }
        }
        Ok(Some(response)) => return super::lease::require_acceptance(response),
        Err(error) => return Err(error),
    };
    let persist = state.persist_path.clone();
    tokio::task::spawn_blocking(move || {
        if let Some(path) = &persist {
            previous.persist_to(path)?;
        }
        *catalog = previous;
        Ok::<_, PickleError>(())
    })
    .await
    .map_err(|error| PickleError::CatalogPersist(error.to_string()))??;
    super::lease::require_acceptance(refusal)
}

impl PickleState {
    /// Query before proving bytes, while the caller excludes local collection.
    pub(crate) async fn registry_gc_generation(&self) -> Result<u64, super::types::PickleError> {
        match self
            .registry_query(super::authority::RegistryQuery::GcGeneration)
            .await?
        {
            super::authority::RegistryQueryResponse::GcGeneration(generation) => Ok(generation),
            _ => Err(super::types::PickleError::ReplicationFailed(
                "invalid registry GC generation response".into(),
            )),
        }
    }

    pub(crate) async fn propose(
        &self,
        mutation: super::authority::RegistryMutation,
    ) -> Result<Option<crate::council::CouncilResponse>, super::types::PickleError> {
        if let Some(forwarder) = &self.forwarder {
            return forwarder
                .write(self.council.as_ref(), mutation)
                .await
                .map(Some);
        }
        let Some(council) = &self.council else {
            return Ok(None);
        };
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            // A follower's council refuses with ForwardToLeader, so only a
            // leader's own clock is ever stamped here.
            council.write(mutation.request(crate::testkit::lease::now_unix_millis())),
        )
        .await
        .map_err(|_| {
            super::types::PickleError::ReplicationFailed(
                "registry proposal timed out; retry to establish acceptance".into(),
            )
        })?
        .map(Some)
        .map_err(|error| super::types::PickleError::ReplicationFailed(error.to_string()))
    }
}

impl PickleState {
    /// Hold the manifest writer guard from arbitration through physical deletion.
    /// Caller cancellation retains ownership; failed persistence deletes nothing.
    pub async fn collect_garbage(
        &self,
        report: super::types::GcReport,
    ) -> Result<Vec<Digest>, super::types::PickleError> {
        let state = self.clone();
        tokio::spawn(async move { state.collect_garbage_owned(report).await })
            .await
            .map_err(|error| {
                super::types::PickleError::CatalogPersist(format!("GC task failed: {error}"))
            })?
    }

    async fn collect_garbage_owned(
        &self,
        report: super::types::GcReport,
    ) -> Result<Vec<Digest>, super::types::PickleError> {
        use super::types::PickleError;
        let mut catalog = Arc::clone(&self.catalog).write_owned().await;
        let authoritative = match self
            .propose(super::authority::RegistryMutation::GarbageCollection(
                report.clone(),
            ))
            .await?
        {
            Some(crate::council::CouncilResponse::GcApproved { approved }) => Some(approved),
            None => None,
            Some(response) => {
                return Err(PickleError::ReplicationFailed(format!(
                    "GC arbitration refused: {response:?}"
                )));
            }
        };
        let store = Arc::clone(&self.store);
        let persist = self.persist_path.clone();
        tokio::task::spawn_blocking(move || {
            let mut next = catalog.clone();
            let approved = match authoritative {
                Some(approved) => {
                    next.apply_gc_report(&super::types::GcReport {
                        node_id: report.node_id,
                        deleted_layers: approved.clone(),
                    });
                    approved
                }
                None => next.apply_gc_report(&report),
            };
            if approved.is_empty() {
                return Ok(Vec::new());
            }
            if let Some(path) = persist {
                next.persist_to(&path)?;
            }
            *catalog = next;
            let referenced = super::gc::referenced_digests(&catalog);
            Ok(super::gc::delete_approved(&store, &approved, &referenced))
        })
        .await
        .map_err(|error| PickleError::CatalogPersist(error.to_string()))?
    }
}

/// Build the OCI Distribution API router.
///
/// Repository names can be multi-segment (`team/app`, `cache/<host>/<repo>`
/// — REG8). Axum can't put a wildcard *before* a fixed suffix like
/// `/blobs/…`, so instead of one route per shape we capture the whole path
/// after `/v2/` with a trailing wildcard and split off the OCI operation
/// suffix ourselves in `dispatch_v2`. The repository name is then
/// whatever precedes that suffix, however many segments it spans.
pub fn router(state: PickleState) -> Router {
    let writers = Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_WRITES));
    let internal_writers = Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_INTERNAL_WRITES));
    Router::new()
        .route("/v2/", get(v2_check))
        .route(
            "/v2/{*rest}",
            get(dispatch_v2)
                .head(dispatch_v2)
                .post(dispatch_v2)
                .patch(dispatch_v2)
                .put(dispatch_v2)
                .delete(dispatch_v2),
        )
        .layer(axum::middleware::from_fn(
            move |request: axum::extract::Request, next: axum::middleware::Next| {
                let writers = if is_internal_storage_route(request.uri().path()) {
                    Arc::clone(&internal_writers)
                } else {
                    Arc::clone(&writers)
                };
                async move {
                    let _permit = if matches!(
                        *request.method(),
                        axum::http::Method::POST
                            | axum::http::Method::PATCH
                            | axum::http::Method::PUT
                            | axum::http::Method::DELETE
                    ) {
                        // Queue rather than refuse at once: docker and
                        // containerd push several layers in parallel and
                        // fail the whole push on a 429. A queued request's
                        // body stays unread on its socket until admitted.
                        match tokio::time::timeout(WRITE_ADMISSION_WAIT, writers.acquire_owned())
                            .await
                        {
                            Ok(Ok(permit)) => Some(permit),
                            Ok(Err(_)) | Err(_) => {
                                return (
                                    StatusCode::TOO_MANY_REQUESTS,
                                    [("retry-after", "1")],
                                    "registry write capacity exhausted",
                                )
                                    .into_response();
                            }
                        }
                    } else {
                        None
                    };
                    next.run(request).await
                }
            },
        ))
        .layer(axum::middleware::from_fn(standard_client_credentials))
        .layer(axum::middleware::from_fn(api_version_header))
        .with_state(state)
}

/// Whether `path` is one of the routes only other cluster nodes call: a copy
/// confirmation or a heal copy. They queue for their own write slots.
fn is_internal_storage_route(path: &str) -> bool {
    path.strip_prefix("/v2/")
        .and_then(parse_v2_route)
        .is_some_and(|route| matches!(route, V2Route::Copy { .. } | V2Route::Replica { .. }))
}

/// Mark every answer as coming from a v2 registry, as the distribution spec
/// asks. docker reads the header on its first `GET /v2/` to decide that this
/// is a registry it can push to, and remembers it when explaining a failure.
async fn api_version_header(
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let mut response = next.run(request).await;
    response.headers_mut().insert(
        "docker-distribution-api-version",
        axum::http::HeaderValue::from_static("registry/2.0"),
    );
    response
}

/// The challenge a TLS registry sends with every 401, so `docker login`,
/// `docker push` and `crane` know to offer the credential they hold.
const BASIC_CHALLENGE: &str = r#"Basic realm="reliaburger""#;

/// What an `Authorization: Basic …` header carried, if it was one.
enum BasicCredential {
    /// No header, or a scheme other than Basic (a bearer is left alone).
    Absent,
    /// The password half of `username:password`: a Reliaburger API token.
    Token(String),
    /// A Basic header that doesn't decode to `username:password`.
    Malformed,
}

/// Read an HTTP Basic credential. The username is ignored: stock clients
/// insist on one, but the token alone identifies the principal, so it
/// carries no authority and checking it would only add a way to get it wrong.
fn basic_credential(headers: &HeaderMap) -> BasicCredential {
    use base64::Engine;
    let Some(value) = headers.get(axum::http::header::AUTHORIZATION) else {
        return BasicCredential::Absent;
    };
    let Some((scheme, encoded)) = value.to_str().ok().and_then(|v| v.split_once(' ')) else {
        return BasicCredential::Absent;
    };
    // RFC 9110 makes the scheme name case-insensitive.
    if !scheme.eq_ignore_ascii_case("basic") {
        return BasicCredential::Absent;
    }
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(encoded.trim())
        .ok()
        .and_then(|bytes| String::from_utf8(bytes).ok());
    match decoded.as_deref().and_then(|pair| pair.split_once(':')) {
        Some((_username, password)) if !password.is_empty() => {
            BasicCredential::Token(password.to_string())
        }
        _ => BasicCredential::Malformed,
    }
}

/// Let stock OCI clients authenticate the way they know how (HTTP Basic),
/// without giving the registry a second authorisation path.
///
/// Over TLS, a Basic credential whose password is an API token is rewritten
/// to the equivalent `Bearer` header before any handler sees it, so every
/// role, repository and lease check below runs exactly as it does for relish
/// and peer replication. Over plaintext, Basic is refused outright, even with
/// a good token and even where the read would be open: accepting it would
/// teach clients that sending the token in the clear works. TLS 401s carry a
/// `WWW-Authenticate: Basic` challenge; plaintext ones never do.
async fn standard_client_credentials(
    mut request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let over_tls = request
        .extensions()
        .get::<crate::sesame::connection::TlsTransport>()
        .is_some();
    let credential = basic_credential(request.headers());
    if !over_tls && !matches!(credential, BasicCredential::Absent) {
        return oci_error(
            StatusCode::UNAUTHORIZED,
            "UNAUTHORIZED",
            "HTTP Basic credentials are only accepted over TLS".to_string(),
        );
    }
    match credential {
        BasicCredential::Absent => {}
        BasicCredential::Token(token) => {
            let Ok(bearer) = axum::http::HeaderValue::from_str(&format!("Bearer {token}")) else {
                return basic_challenge(malformed_basic());
            };
            request
                .headers_mut()
                .insert(axum::http::header::AUTHORIZATION, bearer);
        }
        BasicCredential::Malformed => return basic_challenge(malformed_basic()),
    }
    let response = next.run(request).await;
    if over_tls && response.status() == StatusCode::UNAUTHORIZED {
        return basic_challenge(response);
    }
    response
}

fn malformed_basic() -> Response {
    oci_error(
        StatusCode::UNAUTHORIZED,
        "UNAUTHORIZED",
        "malformed HTTP Basic credentials".to_string(),
    )
}

fn basic_challenge(mut response: Response) -> Response {
    response.headers_mut().insert(
        axum::http::header::WWW_AUTHENTICATE,
        axum::http::HeaderValue::from_static(BASIC_CHALLENGE),
    );
    response
}

/// The parsed shape of an OCI `/v2/{name}/…` request.
enum V2Route {
    /// Internal storage-node confirmation of a complete existing image.
    Copy { name: String, digest: String },
    /// Internal leader request: copy an image from live holders, then
    /// confirm it (#697 heal).
    Replica { name: String, digest: String },
    /// `/v2/{name}/blobs/{digest}`
    Blob { name: String, digest: String },
    /// `/v2/{name}/blobs/uploads/`
    UploadInitiate { name: String },
    /// `/v2/{name}/blobs/uploads/{upload_id}`
    UploadSession { name: String, upload_id: String },
    /// `/v2/{name}/manifests/{reference}`
    Manifest { name: String, reference: String },
    /// `/v2/{name}/tags/list`
    Tags { name: String },
}

/// Parse the path after `/v2/` (with a leading `/` stripped) into a
/// [`V2Route`], recovering the multi-segment repository name (REG8).
///
/// The repository name is everything before the recognised operation
/// suffix. `rest` never contains the leading `/v2/` — axum's `{*rest}`
/// captures only what follows.
fn parse_v2_route(rest: &str) -> Option<V2Route> {
    // `/v2/{name}/blobs/uploads/` and `…/uploads/{id}`
    if let Some((name, tail)) = rest.rsplit_once("/blobs/uploads/") {
        if tail.is_empty() {
            return Some(V2Route::UploadInitiate {
                name: name.to_string(),
            });
        }
        // A further `/` in the upload id shape isn't expected; take the tail.
        return Some(V2Route::UploadSession {
            name: name.to_string(),
            upload_id: tail.to_string(),
        });
    }
    if let Some((name, digest)) = rest.rsplit_once("/blobs/") {
        return Some(V2Route::Blob {
            name: name.to_string(),
            digest: digest.to_string(),
        });
    }
    if let Some((name, reference)) = rest.rsplit_once("/manifests/") {
        return Some(V2Route::Manifest {
            name: name.to_string(),
            reference: reference.to_string(),
        });
    }
    if let Some((name, digest)) = rest.rsplit_once("/copies/") {
        return Some(V2Route::Copy {
            name: name.to_string(),
            digest: digest.to_string(),
        });
    }
    if let Some((name, digest)) = rest.rsplit_once("/replicas/") {
        return Some(V2Route::Replica {
            name: name.to_string(),
            digest: digest.to_string(),
        });
    }
    if let Some(name) = rest.strip_suffix("/tags/list") {
        return Some(V2Route::Tags {
            name: name.to_string(),
        });
    }
    None
}

/// Dispatch every `/v2/{name}/…` request, recovering the multi-segment
/// repository name and routing to the concrete handler (REG8).
#[allow(clippy::too_many_arguments)]
async fn dispatch_v2(
    State(state): State<PickleState>,
    method: axum::http::Method,
    axum::extract::OriginalUri(uri): axum::extract::OriginalUri,
    headers: HeaderMap,
    Query(init_query): Query<InitiateUploadQuery>,
    Query(complete_query): Query<CompleteUploadQueryOpt>,
    replica_client: Option<axum::Extension<super::replication::ReplicaClient>>,
    body: axum::body::Body,
) -> Response {
    use axum::http::Method;

    // Recover the path after `/v2/`. `OriginalUri` preserves percent
    // encoding; we only split on literal ASCII markers, so a repository
    // name that legitimately contains those markers is unaffected.
    let path = uri.path();
    let Some(rest) = path.strip_prefix("/v2/") else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Some(route) = parse_v2_route(rest) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    // #2413: names and tags follow the OCI grammar before anything reads,
    // stores or authorises them.
    if !super::types::valid_repository_name(route.repository()) {
        return oci_error(
            StatusCode::BAD_REQUEST,
            "NAME_INVALID",
            format!("invalid repository name {:?}", route.repository()),
        );
    }
    if let V2Route::Manifest { reference, .. } = &route
        && !super::types::valid_reference(reference)
    {
        return oci_error(
            StatusCode::BAD_REQUEST,
            "TAG_INVALID",
            format!("invalid tag {reference:?}"),
        );
    }

    // O1: writes authorise per handler (they have different role bars and
    // quota checks); reads are uniform, so one gate covers every GET/HEAD.
    if matches!(method, Method::GET | Method::HEAD)
        && let Err(response) = authorise_repository_read(&state, &method, &route, &headers).await
    {
        return response;
    }

    match (method, route) {
        (Method::POST, V2Route::Copy { name, digest }) => {
            if let Err(response) = authorise_internal(&state, &headers, &name).await {
                return response;
            }
            let digest = match Digest::new(&digest) {
                Ok(digest) => digest,
                Err(error) => return registry_write_error(error),
            };
            match tokio::time::timeout(UPLOAD_TIMEOUT, state.confirm_image_copy(&name, &digest))
                .await
            {
                Ok(Ok(receipt)) => Json(receipt).into_response(),
                Ok(Err(error)) => registry_write_error(error),
                Err(_) => StatusCode::GATEWAY_TIMEOUT.into_response(),
            }
        }
        (Method::POST, V2Route::Replica { name, digest }) => {
            if let Err(response) = authorise_internal(&state, &headers, &name).await {
                return response;
            }
            let Some(axum::Extension(super::replication::ReplicaClient(http))) = replica_client
            else {
                return (
                    StatusCode::SERVICE_UNAVAILABLE,
                    "this node has no peer client to copy images with",
                )
                    .into_response();
            };
            let digest = match Digest::new(&digest) {
                Ok(digest) => digest,
                Err(error) => return registry_write_error(error),
            };
            let request: super::replication::ReplicaRequest = match tokio::time::timeout(
                UPLOAD_TIMEOUT,
                axum::body::to_bytes(body, MAX_MANIFEST_BYTES),
            )
            .await
            {
                Ok(Ok(bytes)) => match serde_json::from_slice(&bytes) {
                    Ok(request) => request,
                    Err(error) => {
                        return (StatusCode::BAD_REQUEST, error.to_string()).into_response();
                    }
                },
                Ok(Err(_)) => return StatusCode::PAYLOAD_TOO_LARGE.into_response(),
                Err(_) => return StatusCode::REQUEST_TIMEOUT.into_response(),
            };
            match tokio::time::timeout(
                super::replication::REPLICA_TIMEOUT,
                state.copy_image_from(&name, &digest, &request.sources, &http.client()),
            )
            .await
            {
                Ok(Ok(receipt)) => Json(receipt).into_response(),
                Ok(Err(error)) => registry_write_error(error),
                Err(_) => StatusCode::GATEWAY_TIMEOUT.into_response(),
            }
        }
        (Method::DELETE, V2Route::Manifest { name, reference }) => {
            manifest_delete(&state, &name, &reference, &headers).await
        }
        (Method::HEAD, V2Route::Blob { name, digest }) => blob_head(&state, &name, &digest).await,
        (Method::GET, V2Route::Blob { name, digest }) => blob_get(&state, &name, &digest).await,
        (Method::POST, V2Route::UploadInitiate { name }) => {
            blob_upload_initiate(&state, &name, init_query, &headers, body).await
        }
        (Method::PATCH, V2Route::UploadSession { name, upload_id }) => {
            blob_upload_patch(&state, &name, &upload_id, &headers, body).await
        }
        (Method::PUT, V2Route::UploadSession { name, upload_id }) => {
            let Some(digest) = complete_query.digest else {
                return oci_error(
                    StatusCode::BAD_REQUEST,
                    "DIGEST_INVALID",
                    "upload completion requires a digest query parameter".to_string(),
                );
            };
            blob_upload_complete(&state, &name, &upload_id, &digest, &headers, body).await
        }
        (Method::PUT, V2Route::Manifest { name, reference }) => {
            // Refuse before reading the body; `manifest_put` checks again.
            if let Err(response) = state
                .authorise_write(&headers, &name, RepositoryAccess::WriteManifest)
                .await
            {
                return response;
            }
            match tokio::time::timeout(
                UPLOAD_TIMEOUT,
                axum::body::to_bytes(body, MAX_MANIFEST_BYTES),
            )
            .await
            {
                Ok(Ok(bytes)) => manifest_put(&state, &name, &reference, &headers, bytes).await,
                Ok(Err(_)) => StatusCode::PAYLOAD_TOO_LARGE.into_response(),
                Err(_) => StatusCode::REQUEST_TIMEOUT.into_response(),
            }
        }
        (Method::GET, V2Route::Manifest { name, reference }) => {
            manifest_get(&state, &name, &reference).await
        }
        (Method::HEAD, V2Route::Manifest { name, reference }) => {
            manifest_head(&state, &name, &reference).await
        }
        (Method::GET, V2Route::Tags { name }) => tags_list(&state, &name).await,
        _ => StatusCode::METHOD_NOT_ALLOWED.into_response(),
    }
}

/// Admit only another cluster node (the service principal) to an internal
/// storage route, or anyone on a standalone loopback registry that has no
/// authentication at all.
// `Response` is large but it IS the HTTP reply to send on failure.
#[allow(clippy::result_large_err)]
async fn authorise_internal(
    state: &PickleState,
    headers: &HeaderMap,
    name: &str,
) -> Result<(), Response> {
    let principal = state
        .authorise_write(headers, name, RepositoryAccess::WriteManifest)
        .await?;
    let internal = principal
        .as_ref()
        .is_some_and(|context| context.principal_id == crate::sesame::auth::SYSTEM_PRINCIPAL);
    let anonymous_local = principal.is_none()
        && state.council.is_none()
        && state.forwarder.is_none()
        && state.allow_unauthenticated_bootstrap
        && !super::lease::is_test_repository(name);
    if internal || anonymous_local {
        Ok(())
    } else {
        Err(StatusCode::FORBIDDEN.into_response())
    }
}

impl V2Route {
    /// The repository the request names.
    fn repository(&self) -> &str {
        match self {
            V2Route::Copy { name, .. }
            | V2Route::Replica { name, .. }
            | V2Route::Blob { name, .. }
            | V2Route::UploadInitiate { name }
            | V2Route::UploadSession { name, .. }
            | V2Route::Manifest { name, .. }
            | V2Route::Tags { name } => name,
        }
    }
}

/// Authenticate a GET/HEAD and hold it to the reader's token scope, the way
/// `/v1/status` and the other API reads are.
///
/// A scoped reader may only name repositories in its scope. Blobs are stored
/// once by digest and shared by every repository, so a scoped reader's blob
/// reads and publication require a catalogue reference or a completed upload
/// into this repository. HEAD follows the same rule so clients upload bytes
/// they cannot yet reuse. Physical presence alone confers no authority.
// `Response` is large but it IS the HTTP reply to send on failure.
#[allow(clippy::result_large_err)]
async fn authorise_repository_read(
    state: &PickleState,
    _method: &axum::http::Method,
    route: &V2Route,
    headers: &HeaderMap,
) -> Result<(), Response> {
    let reader = state.authorise_read(headers).await?;
    scope_refusal(reader.as_ref(), route.repository(), RepositoryAccess::Read)?;
    let V2Route::Blob { name, digest } = route else {
        return Ok(());
    };
    if !super::registry_auth::is_scoped(reader.as_ref()) {
        return Ok(());
    }
    let catalog = state
        .catalog_snapshot(name)
        .await
        .map_err(registry_write_error)?;
    let Ok(parsed) = Digest::new(digest) else {
        return Err(StatusCode::BAD_REQUEST.into_response());
    };
    let authority = RepositoryBlobAuthority::new(&state.store, name, &catalog);
    if authority.contains(&parsed).map_err(registry_write_error)? {
        Ok(())
    } else {
        Err(oci_error(
            StatusCode::NOT_FOUND,
            "BLOB_UNKNOWN",
            format!("repository {name} references no blob {digest}"),
        ))
    }
}

// ---------------------------------------------------------------------------
// Version check
// ---------------------------------------------------------------------------

/// `GET /v2/` — OCI version check. Returns 200 OK.
async fn v2_check(State(state): State<PickleState>, headers: HeaderMap) -> Response {
    // The OCI version probe is how a client discovers whether it needs
    // credentials, so it answers 401 like every other read when it must. It
    // names no repository, so there's no scope to check.
    if let Err(response) = state.authorise_read(&headers).await {
        return response;
    }
    Json(serde_json::json!({})).into_response()
}

// ---------------------------------------------------------------------------
// Blob operations
// ---------------------------------------------------------------------------

/// `HEAD /v2/{name}/blobs/{digest}` — check if a blob exists.
async fn blob_head(state: &PickleState, _name: &str, digest_str: &str) -> Response {
    let Ok(digest) = Digest::new(digest_str) else {
        return StatusCode::BAD_REQUEST.into_response();
    };

    if state.store.has_blob(&digest) {
        let size = state.store.blob_size(&digest).unwrap_or(0);
        let mut headers = match registry_headers(&[("docker-content-digest", digest.as_str())]) {
            Ok(headers) => headers,
            Err(status) => return status.into_response(),
        };
        headers.insert(axum::http::header::CONTENT_LENGTH, size.into());
        (StatusCode::OK, headers).into_response()
    } else {
        StatusCode::NOT_FOUND.into_response()
    }
}

/// Response headers from name and value pairs.
///
/// A value that can't go in a header, such as a repository name from the
/// request path with a control character in it, is the client's fault: it
/// gets a 400 instead of a panic in the handler.
fn registry_headers(pairs: &[(&'static str, &str)]) -> Result<HeaderMap, StatusCode> {
    let mut headers = HeaderMap::new();
    for (name, value) in pairs {
        let value =
            axum::http::HeaderValue::from_str(value).map_err(|_| StatusCode::BAD_REQUEST)?;
        headers.insert(*name, value);
    }
    Ok(headers)
}

/// How much of a blob a GET reads from disk at a time (#892).
const BLOB_READ_CHUNK_BYTES: usize = 64 * 1024;

/// `GET /v2/{name}/blobs/{digest}` — download a blob.
///
/// The blob streams from its file a piece at a time. Reading it whole first
/// cost the serving node a copy of the blob per fetch: an upgrade binary is
/// over 100 MB, and the node it was pushed to served it to itself and to the
/// leader at once, on top of its own working set, until the kernel killed
/// it (#892). The file stays readable through its open handle even if
/// garbage collection unlinks the blob while it streams.
async fn blob_get(state: &PickleState, _name: &str, digest_str: &str) -> Response {
    let Ok(digest) = Digest::new(digest_str) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let Ok(file) = crate::off_runtime_drop::open(state.store.blob_path(&digest)).await else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let length = match file.metadata().await {
        Ok(metadata) if metadata.is_file() => metadata.len(),
        Ok(_) => return StatusCode::NOT_FOUND.into_response(),
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };
    let mut headers = match registry_headers(&[
        ("docker-content-digest", digest.as_str()),
        ("content-type", "application/octet-stream"),
    ]) {
        Ok(headers) => headers,
        Err(status) => return status.into_response(),
    };
    headers.insert(axum::http::header::CONTENT_LENGTH, length.into());
    let pieces = tokio_util::io::ReaderStream::with_capacity(file, BLOB_READ_CHUNK_BYTES);
    (
        StatusCode::OK,
        headers,
        axum::body::Body::from_stream(pieces),
    )
        .into_response()
}

/// Query params for POST /v2/{name}/blobs/uploads/ (monolithic upload).
#[derive(Deserialize, Default)]
struct InitiateUploadQuery {
    /// If present, this is a monolithic upload — the body contains the
    /// entire blob and `digest` is the expected content digest.
    digest: Option<String>,
    /// Cross-repository mount source (not implemented, accepted and ignored).
    #[serde(default)]
    _mount: Option<String>,
    /// Cross-repository mount source repository (not implemented).
    #[serde(default)]
    _from: Option<String>,
}

/// `POST /v2/{name}/blobs/uploads/` — initiate (or complete) a blob upload.
///
/// Docker may include `?digest=sha256:...` for monolithic uploads where
/// the entire blob is in the POST body. Without the digest param, this
/// starts a chunked upload session.
async fn blob_upload_initiate(
    state: &PickleState,
    name: &str,
    query: InitiateUploadQuery,
    headers_in: &HeaderMap,
    body: axum::body::Body,
) -> Response {
    // Registry writes require a principal once auth is configured (REG4).
    let principal = match state
        .authorise_write(headers_in, name, RepositoryAccess::WriteBlob)
        .await
    {
        Ok(principal) => principal,
        Err(response) => return response,
    };
    let principal_id = principal
        .as_ref()
        .map(|context| context.principal_id.as_str());
    let access = match state
        .authorise_repository(name, headers_in, principal.as_ref())
        .await
    {
        Ok(access) => access,
        Err(response) => return response,
    };

    // Register monolithic requests too, so cancellation is covered by the TTL reaper.
    if let Some(digest_str) = query.digest {
        if Digest::new(&digest_str).is_err() {
            return StatusCode::BAD_REQUEST.into_response();
        }
        let upload_id = match state
            .initiate_owned_upload(name, principal_id, &access)
            .await
        {
            Ok(id) => id,
            Err(error) => return registry_write_error(error),
        };
        drop(access);
        return blob_upload_complete(state, name, &upload_id, &digest_str, headers_in, body).await;
    }

    // Chunked upload: start a session and register it for TTL tracking.
    match state
        .initiate_owned_upload(name, principal_id, &access)
        .await
    {
        Ok(upload_id) => {
            let location = format!("/v2/{name}/blobs/uploads/{upload_id}");
            match registry_headers(&[
                ("location", &location),
                ("range", "0-0"),
                ("docker-upload-uuid", &upload_id),
            ]) {
                Ok(headers) => (StatusCode::ACCEPTED, headers).into_response(),
                Err(status) => status.into_response(),
            }
        }
        Err(error) => registry_write_error(error),
    }
}

/// `PATCH /v2/{name}/blobs/uploads/{upload_id}` — upload a chunk.
async fn blob_upload_patch(
    state: &PickleState,
    name: &str,
    upload_id: &str,
    headers_in: &HeaderMap,
    body: axum::body::Body,
) -> Response {
    let principal = match state
        .authorise_write(headers_in, name, RepositoryAccess::WriteBlob)
        .await
    {
        Ok(principal) => principal,
        Err(response) => return response,
    };
    let principal_id = principal
        .as_ref()
        .map(|context| context.principal_id.as_str());
    let access = match state
        .authorise_repository(name, headers_in, principal.as_ref())
        .await
    {
        Ok(access) => access,
        Err(response) => return response,
    };
    let Some(writer) = state
        .sessions
        .claim_writer(upload_id, name, principal_id)
        .await
    else {
        return oci_error(
            StatusCode::BAD_REQUEST,
            "BLOB_UPLOAD_UNKNOWN",
            "upload session unknown, busy or belongs to another repository or principal"
                .to_string(),
        );
    };
    // An upload session that outlived its TTL is refused and swept (REG8),
    // so an abandoned push can't dribble chunks into a stale temp forever.
    let now = std::time::SystemTime::now();
    if !state.sessions.touch(upload_id, 0, now).await {
        discard_upload(state, upload_id).await;
        return oci_error(
            StatusCode::BAD_REQUEST,
            "BLOB_UPLOAD_UNKNOWN",
            "upload session unknown or expired".to_string(),
        );
    }
    let _writer = writer;
    let _repository_writer = access;
    if let Err(response) = check_content_range(state, name, upload_id, headers_in).await {
        return response;
    }
    match stream_upload(state, upload_id, body).await {
        Ok(total) => {
            // The OCI distribution spec requires a Location on every
            // chunk response — the URL for the next chunk or final PUT.
            // containers/image 5.29+ (buildah 1.33) reads it strictly:
            // without it, `buildah push` dies with "determining upload
            // URL: http: no Location header in response" (12b.2).
            let location = format!("/v2/{name}/blobs/uploads/{upload_id}");
            let range = format!("0-{}", total.saturating_sub(1));
            match registry_headers(&[
                ("location", &location),
                ("docker-upload-uuid", upload_id),
                ("range", &range),
            ]) {
                Ok(headers) => (StatusCode::ACCEPTED, headers).into_response(),
                Err(status) => status.into_response(),
            }
        }
        Err(response) => response,
    }
}

/// The inclusive byte range a chunk's `Content-Range` claims, read from
/// `<start>-<end>` (the OCI spelling) or `bytes <start>-<end>/<total or *>`
/// (RFC 9110's). `None` when the value is neither, or ends before it starts.
fn parse_content_range(value: &str) -> Option<(u64, u64)> {
    let value = value.strip_prefix("bytes ").unwrap_or(value);
    let range = value.split_once('/').map_or(value, |(range, _)| range);
    let (start, end) = range.split_once('-')?;
    let start: u64 = start.parse().ok()?;
    let end: u64 = end.parse().ok()?;
    (start <= end).then_some((start, end))
}

/// Check a chunk's `Content-Range` before any of its bytes are appended
/// (#2539). A chunk without one is a streamed upload and passes. A chunk
/// that doesn't start where the upload ends gets 416, as the OCI
/// distribution spec says, with the `Range` the registry holds so the client
/// can resume; the session and its bytes stay.
#[allow(clippy::result_large_err)]
async fn check_content_range(
    state: &PickleState,
    name: &str,
    upload_id: &str,
    headers: &HeaderMap,
) -> Result<(), Response> {
    let Some(value) = headers.get(axum::http::header::CONTENT_RANGE) else {
        return Ok(());
    };
    let invalid = |message: String| {
        oci_error(
            StatusCode::BAD_REQUEST,
            "BLOB_UPLOAD_INVALID",
            format!("Content-Range {message}"),
        )
    };
    let Some((start, end)) = value.to_str().ok().and_then(parse_content_range) else {
        return Err(invalid("must be <start>-<end>".to_string()));
    };
    let claimed = end - start + 1;
    let length = headers
        .get(axum::http::header::CONTENT_LENGTH)
        .and_then(|length| length.to_str().ok())
        .and_then(|length| length.parse::<u64>().ok());
    if let Some(length) = length.filter(|length| *length != claimed) {
        return Err(invalid(format!(
            "covers {claimed} bytes but Content-Length is {length}"
        )));
    }
    let held = match state.store.upload_size(upload_id).await {
        Ok(held) => held,
        Err(error) => return Err(registry_write_error(error)),
    };
    if start == held {
        return Ok(());
    }
    let location = format!("/v2/{name}/blobs/uploads/{upload_id}");
    let range = format!("0-{}", held.saturating_sub(1));
    let headers = match registry_headers(&[
        ("location", &location),
        ("docker-upload-uuid", upload_id),
        ("range", &range),
    ]) {
        Ok(headers) => headers,
        Err(status) => return Err(status.into_response()),
    };
    let mut response = oci_error(
        StatusCode::RANGE_NOT_SATISFIABLE,
        "BLOB_UPLOAD_INVALID",
        format!("chunk starts at byte {start}, but the upload holds {held} bytes"),
    );
    response.headers_mut().extend(headers);
    Err(response)
}

/// The calling request owns the writer; retain a fenced session on cleanup error.
async fn discard_upload(state: &PickleState, upload_id: &str) {
    state.sessions.retire(upload_id).await;
    match state.store.cancel_upload(upload_id).await {
        Ok(()) => {
            state.sessions.complete(upload_id).await;
        }
        Err(error) => crate::diag!("pickle: upload {upload_id} cleanup will retry: {error}"),
    }
}

/// Consume one request incrementally. On failure discard its partial upload.
#[allow(clippy::result_large_err)]
async fn stream_upload(
    state: &PickleState,
    upload_id: &str,
    body: axum::body::Body,
) -> Result<u64, Response> {
    let write = async {
        let mut stream = body.into_data_stream();
        let mut received = 0usize;
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|_| StatusCode::BAD_REQUEST.into_response())?;
            received = received.saturating_add(chunk.len());
            if received > MAX_REQUEST_BYTES {
                return Err(StatusCode::PAYLOAD_TOO_LARGE.into_response());
            }
            state
                .store
                .write_upload_chunk(upload_id, &chunk)
                .await
                .map_err(registry_write_error)?;
        }
        state
            .store
            .upload_size(upload_id)
            .await
            .map_err(|_| StatusCode::BAD_REQUEST.into_response())
    };
    let result = match tokio::time::timeout(UPLOAD_TIMEOUT, write).await {
        Ok(result) => result,
        Err(_) => Err(StatusCode::REQUEST_TIMEOUT.into_response()),
    };
    if result.is_err() {
        discard_upload(state, upload_id).await;
    }
    result
}

/// Query params for PUT upload completion. `digest` is optional here so
/// the dispatcher can return a clean OCI error when it's missing, rather
/// than axum's opaque 400.
#[derive(Deserialize, Default)]
struct CompleteUploadQueryOpt {
    digest: Option<String>,
}

/// `PUT /v2/{name}/blobs/uploads/{upload_id}?digest=` — complete upload.
async fn blob_upload_complete(
    state: &PickleState,
    name: &str,
    upload_id: &str,
    digest_str: &str,
    headers_in: &HeaderMap,
    body: axum::body::Body,
) -> Response {
    let principal = match state
        .authorise_write(headers_in, name, RepositoryAccess::WriteBlob)
        .await
    {
        Ok(principal) => principal,
        Err(response) => return response,
    };
    let principal_id = principal
        .as_ref()
        .map(|context| context.principal_id.as_str());
    let access = match state
        .authorise_repository(name, headers_in, principal.as_ref())
        .await
    {
        Ok(access) => access,
        Err(response) => return response,
    };
    let Some(writer) = state
        .sessions
        .claim_writer(upload_id, name, principal_id)
        .await
    else {
        return oci_error(
            StatusCode::BAD_REQUEST,
            "BLOB_UPLOAD_UNKNOWN",
            "upload session unknown, busy or belongs to another repository or principal"
                .to_string(),
        );
    };
    if !state
        .sessions
        .touch(upload_id, 0, std::time::SystemTime::now())
        .await
    {
        discard_upload(state, upload_id).await;
        return oci_error(
            StatusCode::BAD_REQUEST,
            "BLOB_UPLOAD_UNKNOWN",
            "upload session unknown or expired".to_string(),
        );
    }
    let Ok(digest) = Digest::new(digest_str) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "invalid digest"})),
        )
            .into_response();
    };

    if let Err(response) = stream_upload(state, upload_id, body).await {
        return response;
    }

    // The physical cap was enforced as the bytes streamed in (the shared
    // BlobStore budget answers 413); here we only confirm the session's
    // temp file still exists.
    match state.store.upload_size(upload_id).await {
        Ok(_) => {}
        Err(super::types::PickleError::InvalidUploadId(_)) => {
            return StatusCode::BAD_REQUEST.into_response();
        }
        Err(_) => return StatusCode::NOT_FOUND.into_response(),
    }

    state.sessions.retire(upload_id).await;
    let result = state
        .store
        .complete_repository_upload_guarded(upload_id, &digest, writer, access, name)
        .await;
    if result.is_ok() {
        state.sessions.complete(upload_id).await;
    } else {
        discard_upload(state, upload_id).await;
    }
    match result {
        Ok(()) => {
            // Location of the created blob (OCI distribution spec).
            let location = format!("/v2/{name}/blobs/{}", digest.as_str());
            match registry_headers(&[
                ("location", &location),
                ("docker-content-digest", digest.as_str()),
            ]) {
                Ok(headers) => (StatusCode::CREATED, headers).into_response(),
                Err(status) => status.into_response(),
            }
        }
        Err(super::types::PickleError::DigestMismatch { expected, actual }) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "error": format!("digest mismatch: expected {expected}, got {actual}")
            })),
        )
            .into_response(),
        Err(super::types::PickleError::InvalidUploadId(_)) => {
            StatusCode::BAD_REQUEST.into_response()
        }
        Err(
            error @ (super::types::PickleError::StorageQuotaExceeded
            | super::types::PickleError::StorageFileLimitExceeded { .. }),
        ) => registry_write_error(error),
        Err(_) => StatusCode::NOT_FOUND.into_response(),
    }
}

// ---------------------------------------------------------------------------
// Manifest operations
// ---------------------------------------------------------------------------

/// OCI manifest JSON as received from the client.
#[derive(Debug, Deserialize)]
pub(crate) struct OciManifestJson {
    #[serde(rename = "schemaVersion", default)]
    _schema_version: Option<u32>,
    #[serde(rename = "mediaType", default)]
    media_type: Option<String>,
    config: Option<OciDescriptor>,
    #[serde(default)]
    layers: Vec<OciDescriptor>,
    /// Present in manifest lists / OCI image indexes.
    #[serde(default)]
    manifests: Vec<OciDescriptor>,
}

#[derive(Debug, Deserialize)]
struct OciDescriptor {
    digest: String,
    size: u64,
    #[serde(rename = "mediaType", default)]
    media_type: Option<String>,
    /// Present on an image index's entries.
    #[serde(default)]
    platform: Option<OciPlatform>,
}

#[derive(Debug, Deserialize)]
struct OciPlatform {
    os: String,
    architecture: String,
    #[serde(default)]
    variant: Option<String>,
}

/// Parse a pushed manifest or index body: the first thing
/// `PUT /v2/{name}/manifests/{reference}` does with a client's bytes, and
/// what the `oci_manifest_push` fuzz target drives (#1398).
///
/// serde skips a field it doesn't know without checking it, so the typed
/// parse alone takes bytes that aren't JSON: invalid UTF-8, or a lone UTF-16
/// surrogate escape, inside an unknown field. Serving reads the whole
/// document ([`detect_manifest_content_type`]) and would fail on them, then
/// label a Docker manifest as OCI. Parsing the whole document first makes the
/// push and the pull read the same JSON.
pub(crate) fn parse_pushed_manifest(body: &[u8]) -> Result<OciManifestJson, serde_json::Error> {
    serde_json::from_slice::<serde_json::Value>(body)?;
    serde_json::from_slice(body)
}

// What the `oci_manifest_push` fuzz target checks on a parsed body.
#[cfg(any(test, feature = "fuzzing"))]
impl OciManifestJson {
    /// The `mediaType` the body declares, if it declares one.
    pub(crate) fn declared_media_type(&self) -> Option<&str> {
        self.media_type.as_deref()
    }

    /// Every descriptor's digest string, before it is validated.
    pub(crate) fn descriptor_digests(&self) -> impl Iterator<Item = &str> {
        self.config
            .iter()
            .chain(&self.layers)
            .chain(&self.manifests)
            .map(|descriptor| descriptor.digest.as_str())
    }

    /// The platform names an index's entries carry.
    pub(crate) fn platform_names(&self) -> Vec<String> {
        self.manifests
            .iter()
            .filter_map(|descriptor| descriptor.platform.as_ref().map(OciPlatform::name))
            .collect()
    }
}

/// Whether Pickle stores manifests of `media_type`.
#[cfg(any(test, feature = "fuzzing"))]
pub(crate) fn is_supported_media_type(media_type: &str) -> bool {
    MANIFEST_MEDIA_TYPES.contains(&media_type) || INDEX_MEDIA_TYPES.contains(&media_type)
}

impl OciPlatform {
    /// `os/architecture`, plus `/variant` when there is one.
    fn name(&self) -> String {
        match &self.variant {
            Some(variant) => format!("{}/{}/{variant}", self.os, self.architecture),
            None => format!("{}/{}", self.os, self.architecture),
        }
    }
}

/// Media types accepted for single-platform manifests.
const MANIFEST_MEDIA_TYPES: [&str; 2] = [
    "application/vnd.oci.image.manifest.v1+json",
    "application/vnd.docker.distribution.manifest.v2+json",
];

/// Media types accepted for image indexes / manifest lists.
const INDEX_MEDIA_TYPES: [&str; 2] = [
    "application/vnd.oci.image.index.v1+json",
    "application/vnd.docker.distribution.manifest.list.v2+json",
];

fn registry_write_error(error: super::types::PickleError) -> Response {
    let status = match error {
        super::types::PickleError::StorageQuotaExceeded
        | super::types::PickleError::StorageFileLimitExceeded { .. } => {
            StatusCode::PAYLOAD_TOO_LARGE
        }
        super::types::PickleError::LeaseDenied(_) => StatusCode::FORBIDDEN,
        super::types::PickleError::ReplicationFailed(_)
        | super::types::PickleError::RegistryNeedsMtls => StatusCode::SERVICE_UNAVAILABLE,
        super::types::PickleError::ImageLost { .. } => StatusCode::GONE,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    };
    oci_error(status, "DENIED", error.to_string())
}

/// An OCI Distribution error body: `{"errors": [{code, message}]}` —
/// the shape real clients (docker, podman, buildah) know how to print.
fn oci_error(status: StatusCode, code: &str, message: String) -> Response {
    (
        status,
        Json(serde_json::json!({
            "errors": [{ "code": code, "message": message }]
        })),
    )
        .into_response()
}

/// Repository authority uses current catalogue references and durable evidence
/// of bytes uploaded under this repository's exact ownership generation.
struct RepositoryBlobAuthority<'a> {
    store: &'a BlobStore,
    repository: &'a str,
    lease: Option<&'a str>,
    references: std::collections::HashSet<String>,
}

impl<'a> RepositoryBlobAuthority<'a> {
    fn new(store: &'a BlobStore, repository: &'a str, catalog: &'a ManifestCatalog) -> Self {
        Self {
            store,
            repository,
            lease: catalog
                .repository_owners
                .get(repository)
                .map(String::as_str),
            references: catalog.referenced_digest_set(),
        }
    }

    fn contains(&self, digest: &Digest) -> Result<bool, super::types::PickleError> {
        if super::lease::is_test_repository(self.repository) && self.lease.is_none() {
            return Ok(false);
        }
        Ok(self.references.contains(digest.as_str())
            || self
                .store
                .has_repository_upload(digest, self.repository, self.lease)?)
    }
}

/// Validate one manifest descriptor against the local blob store:
/// well-formed digest, blob present (OCI push order puts blobs before
/// the manifest), and size matching what's actually on disk.
///
/// The rejection `Response` is boxed to keep the `Err` variant small
/// (clippy::result_large_err) — rejections are the cold path.
fn check_descriptor(
    store: &BlobStore,
    what: &str,
    descriptor: &OciDescriptor,
    authority: Option<&RepositoryBlobAuthority<'_>>,
) -> Result<LayerDescriptor, Box<Response>> {
    let digest = Digest::new(&descriptor.digest).map_err(|e| {
        Box::new(oci_error(
            StatusCode::BAD_REQUEST,
            "MANIFEST_INVALID",
            format!("{what} digest {:?} is invalid: {e}", descriptor.digest),
        ))
    })?;
    if !store.has_blob(&digest) {
        return Err(Box::new(oci_error(
            StatusCode::BAD_REQUEST,
            "MANIFEST_BLOB_UNKNOWN",
            format!("{what} blob {digest} is not present in the registry"),
        )));
    }
    if let Some(authority) = authority {
        match authority.contains(&digest) {
            Ok(true) => {}
            Ok(false) => {
                return Err(Box::new(oci_error(
                    StatusCode::FORBIDDEN,
                    "DENIED",
                    format!(
                        "{what} blob {digest} has no upload or catalogue authority in this repository"
                    ),
                )));
            }
            Err(error) => return Err(Box::new(registry_write_error(error))),
        }
    }
    let actual_size = store.blob_size(&digest).unwrap_or(0);
    if actual_size != descriptor.size {
        return Err(Box::new(oci_error(
            StatusCode::BAD_REQUEST,
            "MANIFEST_INVALID",
            format!(
                "{what} blob {digest} size mismatch: descriptor says {}, stored blob is {actual_size}",
                descriptor.size
            ),
        )));
    }
    Ok(LayerDescriptor {
        digest,
        size: descriptor.size,
        media_type: descriptor.media_type.clone().unwrap_or_default(),
        platform: None,
    })
}

/// `PUT /v2/{name}/manifests/{reference}` — push a manifest.
///
/// Validates before storing or committing anything (REG3): the body
/// must parse as JSON, carry a known media type (in the body or the
/// `Content-Type` header), and every referenced blob — config and
/// layers for a single-platform manifest, sub-manifests for an image
/// index — must already exist locally with a matching size. Rejections
/// use OCI Distribution error bodies, so real clients print something
/// sensible. Only then are the raw bytes stored as a content-addressed
/// blob and the catalogue commit recorded.
/// Whether `name` is in the reserved pull-through cache namespace (M3).
///
/// The cache stores upstream images under `cache/<host>/<repo>`; only the
/// internal cache-fill path may write there. A bare `cache` repo is fine — the
/// reservation is the `cache/` prefix.
fn is_reserved_cache_repo(name: &str) -> bool {
    name == "cache" || name.starts_with("cache/")
}

async fn manifest_put(
    state: &PickleState,
    name: &str,
    reference: &str,
    headers: &HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let principal = match state
        .authorise_write(headers, name, RepositoryAccess::WriteManifest)
        .await
    {
        Ok(principal) => principal,
        Err(response) => return response,
    };
    if super::lease::is_test_repository(name)
        && principal
            .as_ref()
            .is_some_and(|p| p.principal_id == crate::sesame::auth::SYSTEM_PRINCIPAL)
    {
        return registry_write_error(super::types::PickleError::LeaseDenied(
            "internal replication cannot publish a leased manifest".into(),
        ));
    }
    let access = match state
        .authorise_repository(name, headers, principal.as_ref())
        .await
    {
        Ok(access) => access,
        Err(response) => return response,
    };

    // The `cache/` namespace is reserved for the pull-through cache, filled
    // internally via record_commit (M3). A client push there would let a
    // Deployer plant an image under `cache/<host>/<repo>` that the scheduler
    // exempts from signature checks and upstream::decide treats as a cache hit
    // — poisoning every node's pull of that image and bypassing
    // require_signatures. Refuse it.
    if is_reserved_cache_repo(name) {
        return oci_error(
            StatusCode::FORBIDDEN,
            "DENIED",
            "the cache/ namespace is reserved for the pull-through cache and \
             cannot be pushed to directly"
                .to_string(),
        );
    }

    // Hash the manifest bytes off the async runtime (REG4) — small for a
    // manifest, but this keeps the whole write path off the executor.
    let manifest_digest = {
        let bytes = body.clone();
        match tokio::task::spawn_blocking(move || compute_sha256(&bytes)).await {
            Ok(digest) => digest,
            Err(_) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(serde_json::json!({"error": "manifest hashing failed"})),
                )
                    .into_response();
            }
        }
    };

    // A digest in the reference position (docker pushes sub-manifests
    // as `PUT …/manifests/sha256:…`) must name the bytes it carries.
    if let Ok(reference_digest) = Digest::new(reference)
        && reference_digest != manifest_digest
    {
        return oci_error(
            StatusCode::BAD_REQUEST,
            "DIGEST_INVALID",
            format!(
                "reference digest {reference_digest} does not match body digest {manifest_digest}"
            ),
        );
    }

    let manifest_json = match parse_pushed_manifest(&body) {
        Ok(m) => m,
        Err(e) => {
            return oci_error(
                StatusCode::BAD_REQUEST,
                "MANIFEST_INVALID",
                format!("manifest is not valid json: {e}"),
            );
        }
    };

    // Media type from the body, falling back to Content-Type (the OCI
    // spec lets clients omit the embedded field and set the header).
    let media_type = manifest_json.media_type.clone().or_else(|| {
        headers
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string)
    });
    let Some(media_type) = media_type else {
        return oci_error(
            StatusCode::BAD_REQUEST,
            "MANIFEST_INVALID",
            "manifest has no mediaType and the request has no content-type header".to_string(),
        );
    };

    let authority_catalog = if super::registry_auth::is_scoped(principal.as_ref()) {
        match state.catalog_snapshot(name).await {
            Ok(catalog) => Some(catalog),
            Err(error) => return registry_write_error(error),
        }
    } else {
        None
    };
    let authority = authority_catalog
        .as_ref()
        .map(|catalog| RepositoryBlobAuthority::new(&state.store, name, catalog));
    let manifest = if INDEX_MEDIA_TYPES.contains(&media_type.as_str()) {
        // Image index / manifest list: every sub-manifest must already
        // be in the store (docker pushes them by digest first). The
        // catalogue entry pins the index blob (as its own config
        // descriptor) plus each sub-manifest, so GC keeps them all.
        if manifest_json.manifests.is_empty() {
            return oci_error(
                StatusCode::BAD_REQUEST,
                "MANIFEST_INVALID",
                "image index has no manifests".to_string(),
            );
        }
        let mut sub_manifests = Vec::new();
        for descriptor in &manifest_json.manifests {
            match check_descriptor(&state.store, "sub-manifest", descriptor, authority.as_ref()) {
                // Record the platform the index names, so an image listing
                // can say which platforms the image offers.
                Ok(layer) => sub_manifests.push(LayerDescriptor {
                    platform: descriptor.platform.as_ref().map(OciPlatform::name),
                    ..layer
                }),
                Err(response) => return *response,
            }
        }
        let total_size = body.len() as u64 + sub_manifests.iter().map(|l| l.size).sum::<u64>();
        ImageManifest {
            digest: manifest_digest.clone(),
            config: LayerDescriptor {
                digest: manifest_digest.clone(),
                size: body.len() as u64,
                media_type: media_type.clone(),
                platform: None,
            },
            layers: sub_manifests,
            repository: name.to_string(),
            tags: std::collections::BTreeSet::new(),
            total_size,
            pushed_at: std::time::SystemTime::now(),
            pushed_by: state.node_raft_id,
            signature: None,
        }
    } else if MANIFEST_MEDIA_TYPES.contains(&media_type.as_str()) {
        let Some(config) = &manifest_json.config else {
            return oci_error(
                StatusCode::BAD_REQUEST,
                "MANIFEST_INVALID",
                "manifest has no config descriptor".to_string(),
            );
        };
        let config = match check_descriptor(&state.store, "config", config, authority.as_ref()) {
            Ok(layer) => layer,
            Err(response) => return *response,
        };
        let mut layers = Vec::new();
        for descriptor in &manifest_json.layers {
            match check_descriptor(&state.store, "layer", descriptor, authority.as_ref()) {
                Ok(layer) => layers.push(layer),
                Err(response) => return *response,
            }
        }
        let total_size = config.size + layers.iter().map(|l| l.size).sum::<u64>();
        ImageManifest {
            digest: manifest_digest.clone(),
            config,
            layers,
            repository: name.to_string(),
            tags: std::collections::BTreeSet::new(),
            total_size,
            pushed_at: std::time::SystemTime::now(),
            pushed_by: state.node_raft_id,
            signature: None,
        }
    } else {
        return oci_error(
            StatusCode::BAD_REQUEST,
            "MANIFEST_INVALID",
            format!("unsupported manifest mediaType: {media_type}"),
        );
    };

    // Validation passed: store the exact bytes (content addressing must
    // see what the client sent, not a re-serialisation) off the runtime,
    // then commit.
    if let Err(e) = store_blob_off_runtime(
        state,
        body.to_vec(),
        manifest_digest.clone(),
        access.guard.clone(),
    )
    .await
    {
        return registry_write_error(e);
    }
    if let Err(error) =
        record_commit_with_access(state, manifest, reference.to_string(), &access).await
    {
        return registry_write_error(error);
    }

    let mut headers = match registry_headers(&[("docker-content-digest", manifest_digest.as_str())])
    {
        Ok(headers) => headers,
        Err(status) => return status.into_response(),
    };
    // Cluster metadata is committed. Blob redundancy still converges through
    // the heal loop, so acceptance must not claim that replication has finished.
    headers.insert(
        "oci-replication",
        axum::http::HeaderValue::from_static("pending"),
    );
    (StatusCode::CREATED, headers).into_response()
}

/// `GET /v2/{name}/manifests/{reference}` — pull a manifest.
///
/// `reference` can be a tag (e.g. `latest`) or a digest (e.g. `sha256:abc...`).
/// Docker pulls sub-manifests by digest when resolving manifest lists.
async fn manifest_get(state: &PickleState, name: &str, reference: &str) -> Response {
    // Shared blob bytes do not establish that this repository still exists.
    // Tags and digests must both resolve through its current metadata.
    let catalog = match state.catalog_snapshot(name).await {
        Ok(catalog) => catalog,
        Err(error) => return registry_write_error(error),
    };
    let manifest = match Digest::new(reference) {
        Ok(digest) => catalog.get_repository_manifest(name, digest.as_str()),
        Err(_) => catalog.get_manifest_by_tag(name, reference),
    };
    let Some(manifest) = manifest else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let digest = manifest.digest.clone();
    let store = state.store.clone();
    let read_digest = digest.clone();
    let data = match tokio::task::spawn_blocking(move || store.read_blob(&read_digest)).await {
        Ok(Ok(data)) => data,
        Ok(Err(_)) => return StatusCode::NOT_FOUND.into_response(),
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };
    axum::http::Response::builder()
        .status(StatusCode::OK)
        .header("content-type", detect_manifest_content_type(&data))
        .header("docker-content-digest", digest.as_str())
        .body(axum::body::Body::from(data))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

/// `HEAD /v2/{name}/manifests/{reference}` — does a manifest exist?
///
/// The GET's status and headers with the body dropped. `crane` and
/// containerd ask this before every manifest push and pull, and treat any
/// answer but 200 or 404 as fatal, so a registry without it can't take a push
/// from them at all.
async fn manifest_head(state: &PickleState, name: &str, reference: &str) -> Response {
    let (mut parts, body) = manifest_get(state, name, reference).await.into_parts();
    if parts.status == StatusCode::OK
        && let Some(length) = axum::body::HttpBody::size_hint(&body).exact()
    {
        parts.headers.insert(
            axum::http::header::CONTENT_LENGTH,
            axum::http::HeaderValue::from(length),
        );
    }
    Response::from_parts(parts, axum::body::Body::empty())
}

/// Detect the correct content-type for a manifest blob.
///
/// A manifest that names its own `mediaType` is served as that type: docker
/// refuses a Docker schema 2 manifest labelled as OCI. One that doesn't is
/// an OCI index if it lists manifests, else an OCI image manifest.
pub(crate) fn detect_manifest_content_type(data: &[u8]) -> &'static str {
    let Ok(json) = serde_json::from_slice::<serde_json::Value>(data) else {
        return "application/vnd.oci.image.manifest.v1+json";
    };
    let declared = json.get("mediaType").and_then(|value| value.as_str());
    if let Some(known) = MANIFEST_MEDIA_TYPES
        .iter()
        .chain(INDEX_MEDIA_TYPES.iter())
        .find(|known| Some(**known) == declared)
    {
        return known;
    }
    if json.get("manifests").is_some() {
        return "application/vnd.oci.image.index.v1+json";
    }
    "application/vnd.oci.image.manifest.v1+json"
}

// ---------------------------------------------------------------------------
// Tags
// ---------------------------------------------------------------------------

/// `GET /v2/{name}/tags/list` — list tags for a repository.
async fn tags_list(state: &PickleState, name: &str) -> Response {
    // Read the authoritative catalogue (REG2): a repository a peer pushed
    // must list its tags here too, not only where the PUT landed.
    let catalog = match state.catalog_snapshot(name).await {
        Ok(catalog) => catalog,
        Err(error) => return registry_write_error(error),
    };
    let tags = catalog.tags_for_repository(name);
    Json(serde_json::json!({
        "name": name,
        "tags": tags,
    }))
    .into_response()
}

// ---------------------------------------------------------------------------
// Tag deletion and expiry (#697)
// ---------------------------------------------------------------------------

/// `DELETE /v2/{name}/manifests/{tag}` — remove a tag.
///
/// Authorised exactly like a push: the caller needs repository write scope.
/// The manifest stays in the catalogue, untagged and still pullable by
/// digest, until expiry removes it `gc_retain_days` later. Deleting by
/// digest answers `405 UNSUPPORTED`: an image leaves only by losing its tags.
async fn manifest_delete(
    state: &PickleState,
    name: &str,
    reference: &str,
    headers: &HeaderMap,
) -> Response {
    if let Err(response) = state
        .authorise_write(headers, name, RepositoryAccess::WriteManifest)
        .await
    {
        return response;
    }
    if Digest::new(reference).is_ok() {
        return oci_error(
            StatusCode::METHOD_NOT_ALLOWED,
            "UNSUPPORTED",
            "deleting a manifest by digest is not supported: delete its tags and \
             expiry removes it after gc_retain_days"
                .to_string(),
        );
    }
    if is_reserved_cache_repo(name) || super::lease::is_test_repository(name) {
        return oci_error(
            StatusCode::FORBIDDEN,
            "DENIED",
            "cache/ and test-lease repositories are cleaned up by Reliaburger, not by tag deletion"
                .to_string(),
        );
    }
    let catalog = match state.catalog_snapshot(name).await {
        Ok(catalog) => catalog,
        Err(error) => return registry_write_error(error),
    };
    if catalog.get_manifest_by_tag(name, reference).is_none() {
        return oci_error(
            StatusCode::NOT_FOUND,
            "MANIFEST_UNKNOWN",
            format!("{name}:{reference} is not in the registry"),
        );
    }
    let delete = super::types::DeleteTag {
        repository: name.to_string(),
        tag: reference.to_string(),
        deleted_at_unix_ms: crate::testkit::lease::now_unix_millis(),
    };
    match state.delete_tag(delete).await {
        Ok(()) => StatusCode::ACCEPTED.into_response(),
        Err(error) => registry_write_error(error),
    }
}

impl PickleState {
    /// Untag `repository:tag` in the authoritative catalogue: through Raft
    /// in a cluster (the leader stamps the deletion time), locally and
    /// persisted on a standalone node.
    pub async fn delete_tag(
        &self,
        delete: super::types::DeleteTag,
    ) -> Result<(), super::types::PickleError> {
        if let Some(response) = self
            .propose(super::authority::RegistryMutation::DeleteTag(
                delete.clone(),
            ))
            .await?
        {
            super::lease::require_acceptance(response)?;
        }
        // Standalone this is the catalogue. In a cluster it keeps this node's
        // local view honest about a tag it may have pushed itself.
        let mut catalog = Arc::clone(&self.catalog).write_owned().await;
        let persist = self.persist_path.clone();
        tokio::task::spawn_blocking(move || {
            let mut next = catalog.clone();
            if !next.apply_delete_tag(&delete) {
                return Ok(());
            }
            if let Some(path) = persist {
                next.persist_to(&path)?;
            }
            *catalog = next;
            Ok(())
        })
        .await
        .map_err(|error| super::types::PickleError::CatalogPersist(error.to_string()))?
    }

    /// Expire every manifest untagged for at least `retain` at `now_unix_ms`
    /// that nothing in `pinned` (digests apps and jobs pin) protects.
    ///
    /// On a cluster's leader each expiry is proposed through Raft, where the
    /// state machine rechecks it against desired state; a follower or worker
    /// does nothing, because only the leader plans expiry. A standalone node
    /// applies the same rule to its own catalogue. Returns what expired.
    pub async fn expire_untagged_manifests(
        &self,
        now_unix_ms: u64,
        retain: std::time::Duration,
        pinned: &std::collections::HashSet<String>,
    ) -> Result<Vec<super::types::ExpireManifest>, super::types::PickleError> {
        use super::types::PickleError;
        if let Some(council) = &self.council {
            if !council.is_leader().await {
                return Ok(Vec::new());
            }
            let mut pinned = pinned.clone();
            let candidates = council
                .read_desired(|desired| {
                    pinned.extend(desired.pinned_image_digests());
                    desired
                        .manifest_catalog
                        .expirable_manifests(now_unix_ms, retain, &pinned)
                })
                .await;
            let mut expired = Vec::new();
            for expire in candidates {
                match council
                    .write(crate::council::RaftRequest::ExpireManifest(expire.clone()))
                    .await
                    .map_err(|error| PickleError::ReplicationFailed(error.to_string()))?
                {
                    crate::council::CouncilResponse::Refused { reason } => {
                        crate::diag!(
                            "pickle: expiry of {}@{} refused: {reason}",
                            expire.repository,
                            expire.digest.as_str()
                        );
                    }
                    _ => expired.push(expire),
                }
            }
            return Ok(expired);
        }
        if self.forwarder.is_some() {
            return Ok(Vec::new());
        }
        let mut catalog = Arc::clone(&self.catalog).write_owned().await;
        let persist = self.persist_path.clone();
        let pinned = pinned.clone();
        tokio::task::spawn_blocking(move || {
            let mut next = catalog.clone();
            let mut expired = Vec::new();
            for expire in next.expirable_manifests(now_unix_ms, retain, &pinned) {
                if next.apply_expire_manifest(&expire, &pinned).is_ok() {
                    expired.push(expire);
                }
            }
            if expired.is_empty() {
                return Ok(expired);
            }
            if let Some(path) = persist {
                next.persist_to(&path)?;
            }
            *catalog = next;
            Ok(expired)
        })
        .await
        .map_err(|error| PickleError::CatalogPersist(error.to_string()))?
    }

    /// Tag retention (#2539): untag every tag beyond its repository's newest
    /// `keep`, oldest first, unless something pins it. `active` holds the
    /// image references running on this node; desired state's apps, jobs
    /// and active upgrade are added here (and rechecked at apply).
    ///
    /// Only the leader plans, through Raft; a standalone registry applies to
    /// its own catalogue; a follower or forwarder does nothing. Returns the
    /// tags untagged. Their images expire `gc_retain_days` later.
    pub async fn prune_tags(
        &self,
        now_unix_ms: u64,
        keep: std::num::NonZeroU32,
        active: &std::collections::HashSet<String>,
    ) -> Result<Vec<super::types::PruneTag>, super::types::PickleError> {
        use super::types::PickleError;
        if let Some(council) = &self.council {
            if !council.is_leader().await {
                return Ok(Vec::new());
            }
            let plan = council
                .read_desired(|desired| {
                    let mut pins = desired.tag_pins();
                    for image in active {
                        pins.pin_image(image);
                    }
                    desired
                        .manifest_catalog
                        .tags_beyond_keep(keep, now_unix_ms, &pins)
                })
                .await;
            let mut pruned = Vec::new();
            for prune in plan {
                match council
                    .write(crate::council::RaftRequest::PruneTag(prune.clone()))
                    .await
                    .map_err(|error| PickleError::ReplicationFailed(error.to_string()))?
                {
                    crate::council::CouncilResponse::Refused { reason } => {
                        crate::diag!(
                            "pickle: untagging {}:{} refused: {reason}",
                            prune.repository,
                            prune.tag
                        );
                    }
                    _ => pruned.push(prune),
                }
            }
            return Ok(pruned);
        }
        if self.forwarder.is_some() {
            return Ok(Vec::new());
        }
        let mut pins = super::types::TagPins::default();
        for image in active {
            pins.pin_image(image);
        }
        let mut catalog = Arc::clone(&self.catalog).write_owned().await;
        let persist = self.persist_path.clone();
        tokio::task::spawn_blocking(move || {
            let mut next = catalog.clone();
            let mut pruned = Vec::new();
            for prune in next.tags_beyond_keep(keep, now_unix_ms, &pins) {
                if next.apply_prune_tag(&prune, &pins).is_ok() {
                    pruned.push(prune);
                }
            }
            if pruned.is_empty() {
                return Ok(pruned);
            }
            if let Some(path) = persist {
                next.persist_to(&path)?;
            }
            *catalog = next;
            Ok(pruned)
        })
        .await
        .map_err(|error| PickleError::CatalogPersist(error.to_string()))?
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    /// How long a test waits for something that takes milliseconds here
    /// and, when it's broken, never happens: only that hang fails (#2955).
    const PICKLE_HANG_GUARD: std::time::Duration = std::time::Duration::from_secs(30);

    #[tokio::test]
    async fn copy_confirmation_rehashes_all_blobs_and_persists_without_replaying_tags() {
        let (mut state, directory) = test_state();
        state.persist_path = Some(directory.path().join("catalog.json"));
        let config = compute_sha256(b"configuration");
        state.store.write_blob(b"configuration", &config).unwrap();
        let body = manifest_body(&config, 13);
        let digest = compute_sha256(&body);
        let app = router(state.clone());
        assert_eq!(
            put_manifest(&app, "/v2/ordinary/manifests/latest", body.clone())
                .await
                .status(),
            StatusCode::CREATED
        );
        // Model committed metadata from another storage node.
        for holders in state.catalog.write().await.layer_locations.values_mut() {
            *holders = std::collections::BTreeSet::from([99]);
        }
        let tags = state.catalog.read().await.tags.clone();
        std::fs::write(state.store.blob_path(&config), b"corrupt").unwrap();
        assert!(matches!(
            state.confirm_image_copy("ordinary", &digest).await,
            Err(super::super::types::PickleError::DigestMismatch { .. })
        ));
        assert_eq!(
            state.catalog.read().await.layer_holders(digest.as_str()),
            std::collections::BTreeSet::from([99])
        );
        std::fs::write(state.store.blob_path(&config), b"configuration").unwrap();
        state.store.delete_blob(&digest).unwrap();
        assert!(state.confirm_image_copy("ordinary", &digest).await.is_err());
        state.store.write_blob(&body, &digest).unwrap();
        let receipt = state.confirm_image_copy("ordinary", &digest).await.unwrap();
        assert_eq!(receipt.node_id, state.node_raft_id);
        let persisted = ManifestCatalog::load_from(state.persist_path.as_ref().unwrap()).unwrap();
        for blob in [&config, &digest] {
            assert_eq!(
                persisted.layer_holders(blob.as_str()),
                std::collections::BTreeSet::from([7, 99])
            );
        }
        assert_eq!(persisted.tags, tags);
        assert!(state.confirm_image_copy("missing", &digest).await.is_err());
        state.catalog.write().await.retire_repository("ordinary");
        assert!(state.confirm_image_copy("ordinary", &digest).await.is_err());
    }

    #[tokio::test]
    async fn copy_confirmation_requires_service_authority_when_authentication_is_configured() {
        let (mut state, _directory) = test_state();
        let token = crate::sesame::token::create_token(
            "admin",
            crate::sesame::types::ApiRole::Admin,
            crate::sesame::types::TokenScope::default(),
            None,
        )
        .unwrap();
        let tokens = crate::sesame::auth::new_token_store();
        tokens.write().await.push(token.token);
        state.auth = Some(crate::sesame::auth::AuthState::new(
            tokens,
            Some("internal".into()),
        ));
        state.allow_unauthenticated_bootstrap = false;
        let config = compute_sha256(b"config");
        state.store.write_blob(b"config", &config).unwrap();
        let body = manifest_body(&config, 6);
        let digest = compute_sha256(&body);
        // Use the same authenticated OCI publication path before testing the internal route.
        let app = router(state.clone());
        let response = app
            .clone()
            .oneshot(
                axum::http::Request::put("/v2/ordinary/manifests/latest")
                    .header("authorization", format!("Bearer {}", token.plaintext))
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);
        for (bearer, expected) in [
            (None, StatusCode::UNAUTHORIZED),
            (Some(token.plaintext.as_str()), StatusCode::FORBIDDEN),
            (Some("internal"), StatusCode::OK),
        ] {
            let mut request =
                axum::http::Request::post(format!("/v2/ordinary/copies/{}", digest.as_str()));
            if let Some(bearer) = bearer {
                request = request.header("authorization", format!("Bearer {bearer}"));
            }
            let response = app
                .clone()
                .oneshot(request.body(Body::empty()).unwrap())
                .await
                .unwrap();
            let status = response.status();
            let body = axum::body::to_bytes(response.into_body(), 4096)
                .await
                .unwrap();
            assert_eq!(status, expected, "{}", String::from_utf8_lossy(&body));
        }
    }

    #[tokio::test]
    async fn monolithic_upload_reaches_disk_before_the_request_finishes() {
        let (state, dir) = test_state();
        let store = Arc::clone(&state.store);
        let digest = compute_sha256(b"firstsecond");
        let app = router(state);
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<axum::body::Bytes, std::io::Error>>(1);
        let request = axum::http::Request::builder()
            .method("POST")
            .uri(format!("/v2/web/blobs/uploads/?digest={}", digest.as_str()))
            .body(Body::from_stream(
                tokio_stream::wrappers::ReceiverStream::new(rx),
            ))
            .unwrap();
        let task = tokio::spawn(async move { app.oneshot(request).await.unwrap() });
        tx.send(Ok(axum::body::Bytes::from_static(b"first")))
            .await
            .unwrap();
        // The rest of the body is held back, so a buffering handler never
        // writes: the bound only catches that hang (#2955).
        let reached_disk = tokio::time::timeout(PICKLE_HANG_GUARD, async {
            loop {
                if let Ok(mut entries) = tokio::fs::read_dir(dir.path().join("uploads")).await {
                    while let Some(entry) = entries.next_entry().await.unwrap() {
                        if entry.metadata().await.unwrap().len() == 5 {
                            return;
                        }
                    }
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await;
        if reached_disk.is_err() {
            task.abort();
        }
        assert!(
            reached_disk.is_ok(),
            "request was buffered until EOF instead of streamed to disk"
        );
        tx.send(Ok(axum::body::Bytes::from_static(b"second")))
            .await
            .unwrap();
        drop(tx);
        assert_eq!(task.await.unwrap().status(), StatusCode::CREATED);
        assert_eq!(store.read_blob(&digest).unwrap(), b"firstsecond");
    }

    #[tokio::test]
    async fn unauthorised_upload_is_refused_without_reading_the_body() {
        let (state, _dir, _) = read_gated_state().await;
        let app = router(state);
        let body = Body::from_stream(futures_util::stream::pending::<
            Result<axum::body::Bytes, std::io::Error>,
        >());
        let request = axum::http::Request::builder()
            .method("POST")
            .uri("/v2/web/blobs/uploads/")
            .body(body)
            .unwrap();
        // The body never arrives, so a handler that read it first never
        // answers: the bound only catches that hang (#2955).
        let response = tokio::time::timeout(PICKLE_HANG_GUARD, app.oneshot(request)).await;
        assert_eq!(
            response
                .expect("auth must precede body consumption")
                .unwrap()
                .status(),
            StatusCode::UNAUTHORIZED
        );
    }

    /// Fill every write slot with an upload whose body never arrives.
    fn stalled_writers(
        app: &Router,
    ) -> Vec<futures_util::future::BoxFuture<'static, Result<Response, std::convert::Infallible>>>
    {
        let digest = compute_sha256(b"data");
        (0..MAX_CONCURRENT_WRITES)
            .map(|_| {
                let body = Body::from_stream(futures_util::stream::pending::<
                    Result<axum::body::Bytes, std::io::Error>,
                >());
                let request = axum::http::Request::builder()
                    .method("POST")
                    .uri(format!("/v2/web/blobs/uploads/?digest={}", digest.as_str()))
                    .body(body)
                    .unwrap();
                let writer: futures_util::future::BoxFuture<'static, _> =
                    Box::pin(app.clone().oneshot(request));
                writer
            })
            .collect()
    }

    fn start_upload() -> axum::http::Request<Body> {
        axum::http::Request::builder()
            .method("POST")
            .uri("/v2/web/blobs/uploads/")
            .body(Body::empty())
            .unwrap()
    }

    #[tokio::test(start_paused = true)]
    async fn registry_refuses_excess_writers_without_buffering_their_bodies() {
        let (state, _dir) = test_state();
        let app = router(state);
        let mut writers = stalled_writers(&app);
        for writer in &mut writers {
            assert!(futures_util::poll!(writer.as_mut()).is_pending());
        }
        // The excess writer waits for a slot, then gives up with 429.
        let response = app.oneshot(start_upload()).await.unwrap();
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(response.headers()["retry-after"], "1");
        drop(writers);
    }

    /// docker and containerd push several layers at once and never retry a
    /// 429, so a writer over the limit queues for a slot instead.
    #[tokio::test(start_paused = true)]
    async fn an_excess_writer_waits_for_a_free_slot_instead_of_failing() {
        let (state, _dir) = test_state();
        let app = router(state);
        let mut writers = stalled_writers(&app);
        for writer in &mut writers {
            assert!(futures_util::poll!(writer.as_mut()).is_pending());
        }
        let mut waiting = Box::pin(app.clone().oneshot(start_upload()));
        assert!(futures_util::poll!(waiting.as_mut()).is_pending());
        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
        assert!(futures_util::poll!(waiting.as_mut()).is_pending());

        // One stalled upload goes away; its slot admits the waiter.
        drop(writers.pop());
        let response = waiting.await.unwrap();
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        drop(writers);
    }

    /// #2520: a stock client sends a layer in one request, so the manual
    /// has to say how big and how slow that request may be, and how many
    /// run at once. The numbers come from the constants, so they can't drift.
    #[test]
    fn the_manual_states_the_registry_push_limits() {
        let manual = include_str!("../../docs/manual/11_images-and-volumes.md");
        let size = format!("{} MiB", MAX_REQUEST_BYTES / (1024 * 1024));
        let timeout = format!("{} minutes", UPLOAD_TIMEOUT.as_secs() / 60);
        let writers = format!("{} write requests", number_word(MAX_CONCURRENT_WRITES));
        let wait = format!("{} minutes", WRITE_ADMISSION_WAIT.as_secs() / 60);
        for fact in [size, timeout, writers, wait] {
            assert!(manual.contains(&fact), "the manual doesn't say {fact:?}");
        }
    }

    fn number_word(number: usize) -> &'static str {
        ["zero", "one", "two", "three", "four", "five", "six"]
            .get(number)
            .copied()
            .unwrap_or("many")
    }

    /// #2466: a slot can be held for a whole upload (`UPLOAD_TIMEOUT`), so a
    /// queued writer waits at least that long. A layer pushed beside four
    /// slow ones mustn't fail with a 429 that docker never retries.
    #[tokio::test(start_paused = true)]
    async fn a_queued_writer_outlasts_a_slow_but_live_upload() {
        let (state, _dir) = test_state();
        let app = router(state);
        let mut writers = stalled_writers(&app);
        for writer in &mut writers {
            assert!(futures_util::poll!(writer.as_mut()).is_pending());
        }
        let mut waiting = Box::pin(app.clone().oneshot(start_upload()));
        assert!(futures_util::poll!(waiting.as_mut()).is_pending());
        tokio::time::sleep(std::time::Duration::from_secs(120)).await;
        assert!(futures_util::poll!(waiting.as_mut()).is_pending());

        drop(writers.pop());
        let response = waiting.await.unwrap();
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        drop(writers);
    }

    /// #2466: a heal copy (`/replicas/`) can hold its request for
    /// `REPLICA_TIMEOUT`; it takes an internal slot, never a client's.
    #[tokio::test(start_paused = true)]
    async fn a_running_replica_copy_leaves_every_client_write_slot_free() {
        let (state, _dir) = test_state();
        let app = router(state).layer(axum::Extension(super::super::replication::ReplicaClient(
            crate::cluster::ClusterHttp::plaintext_with_client(reqwest::Client::new()),
        )));
        let digest = compute_sha256(b"image");
        let replica = axum::http::Request::builder()
            .method("POST")
            .uri(format!("/v2/web/replicas/{}", digest.as_str()))
            .body(Body::from_stream(futures_util::stream::pending::<
                Result<axum::body::Bytes, std::io::Error>,
            >()))
            .unwrap();
        let mut replica = Box::pin(app.clone().oneshot(replica));
        assert!(futures_util::poll!(replica.as_mut()).is_pending());
        let mut writers = stalled_writers(&app);
        writers.truncate(MAX_CONCURRENT_WRITES - 1);
        for writer in &mut writers {
            assert!(futures_util::poll!(writer.as_mut()).is_pending());
        }
        // Three client slots are taken; the fourth is still free.
        // Were the copy holding a client slot, this would queue until the
        // admission wait ran out and answer 429.
        let response = app.clone().oneshot(start_upload()).await.unwrap();
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        drop(writers);
        drop(replica);
    }

    async fn serve_peer_body(
        body: Vec<u8>,
    ) -> (super::super::replication::Peer, tokio::task::JoinHandle<()>) {
        let app = Router::new().fallback(axum::routing::get(move || {
            let body = body.clone();
            async move { body }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let peer = super::super::replication::Peer {
            node_id: 2,
            base_url: format!("http://{}", listener.local_addr().unwrap()),
        };
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (peer, server)
    }

    #[tokio::test]
    async fn peer_pull_cleans_up_corrupt_and_unpublishable_uploads() {
        let digest = compute_sha256(b"valid");
        for rename_failure in [false, true] {
            let (state, directory) = test_state();
            let bytes = if rename_failure { b"valid" } else { b"wrong" };
            let (peer, server) = serve_peer_body(bytes.to_vec()).await;
            if rename_failure {
                std::fs::create_dir_all(state.store.blob_path(&digest)).unwrap();
            }
            assert!(
                state
                    .pull_peer_blob(
                        &peer,
                        "ordinary",
                        &digest,
                        &reqwest::Client::new(),
                        idle_limits(std::time::Duration::from_secs(2))
                    )
                    .await
                    .is_err()
            );
            // A directory squatting on the blob path can't be read, so the
            // pull now refuses at cache verification, before any upload
            // exists; either way no temporary file may survive.
            let uploads = std::fs::read_dir(directory.path().join("uploads"))
                .map(Iterator::count)
                .unwrap_or(0);
            assert_eq!(uploads, 0);
            assert!(
                state
                    .sessions
                    .sweep(std::time::SystemTime::now() + std::time::Duration::from_secs(7200))
                    .await
                    .is_empty()
            );
            server.abort();
            let _ = server.await;
        }
    }

    #[tokio::test]
    async fn peer_pull_retains_failed_temporary_file_deletion_for_retry() {
        let (state, directory) = test_state();
        let (peer, server) = serve_peer_body(b"valid".to_vec()).await;
        let pause = state.sessions.pause_registration().await;
        let owner = state.clone();
        let pull = tokio::spawn(async move {
            owner
                .pull_peer_blob(
                    &peer,
                    "ordinary",
                    &compute_sha256(b"valid"),
                    &reqwest::Client::new(),
                    // Registration is paused while the test swaps the file,
                    // so the idle limit has to outlast a busy host's swap
                    // (#2955).
                    idle_limits(PICKLE_HANG_GUARD),
                )
                .await
        });
        let uploads = directory.path().join("uploads");
        let file = tokio::time::timeout(PICKLE_HANG_GUARD, async {
            loop {
                if let Ok(entries) = std::fs::read_dir(&uploads)
                    && let Some(entry) = entries.flatten().next()
                {
                    break entry.path();
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        let id = file.file_name().unwrap().to_str().unwrap().to_owned();
        std::fs::remove_file(&file).unwrap();
        std::fs::create_dir(&file).unwrap();
        drop(pause);
        let error = pull.await.unwrap().unwrap_err();
        assert!(
            error.to_string().contains("cleanup remains pending"),
            "{error}"
        );
        assert_eq!(
            state.sessions.sweep(std::time::SystemTime::now()).await,
            vec![id]
        );
        assert_eq!(
            state
                .sessions
                .cleanup_expired(&state.store, std::time::SystemTime::now())
                .await
                .len(),
            1
        );
        std::fs::remove_dir(&file).unwrap();
        assert!(
            state
                .sessions
                .cleanup_expired(&state.store, std::time::SystemTime::now())
                .await
                .is_empty()
        );
        assert!(
            state
                .sessions
                .sweep(std::time::SystemTime::now())
                .await
                .is_empty()
        );
        server.abort();
        let _ = server.await;
    }

    #[tokio::test]
    async fn peer_pull_requires_active_repository_ownership_even_for_cached_bytes() {
        let (state, directory, _owner, _other) = leased_registry_state().await;
        let repository = "rbtest-run1/web";
        let digest = compute_sha256(b"valid");
        state.store.write_blob(b"valid", &digest).unwrap();
        let peer = super::super::replication::Peer {
            node_id: 2,
            base_url: "http://127.0.0.1:1".into(),
        };
        let client = reqwest::Client::new();
        let timeout = idle_limits(std::time::Duration::from_millis(50));
        assert!(
            state
                .pull_peer_blob(&peer, repository, &digest, &client, timeout)
                .await
                .is_err()
        );
        let lease = state.test_leases.get("run1").await.unwrap();
        state
            .test_leases
            .register_registry_writer(
                "run1",
                repository,
                99,
                Some(&lease.owner_id),
                crate::testkit::lease::now_unix_millis(),
            )
            .await
            .unwrap();
        state
            .pull_peer_blob(&peer, repository, &digest, &client, timeout)
            .await
            .unwrap();
        assert!(
            state.test_leases.get("run1").await.unwrap().repositories[repository]
                .contains(&state.node_raft_id)
        );
        assert_eq!(
            ManifestCatalog::load_from(&directory.path().join("catalog.json"))
                .unwrap()
                .repository_owners[repository],
            "run1"
        );
        state.test_leases.begin_cleanup("run1", None).await.unwrap();
        assert!(
            state
                .pull_peer_blob(&peer, repository, &digest, &client, timeout)
                .await
                .is_err()
        );
        assert_eq!(state.store.read_blob(&digest).unwrap(), b"valid");
    }

    #[tokio::test]
    async fn admitted_parallel_pull_finishes_while_repository_cleanup_is_queued() {
        let (state, _directory, _owner, _other) = leased_registry_state().await;
        let repository = "rbtest-run1/web";
        let lease = state.test_leases.get("run1").await.unwrap();
        let access = state
            .admit_repository_write(repository, Some("run1"), Some(&lease.owner_id), false)
            .await
            .unwrap();
        state.test_leases.begin_cleanup("run1", None).await.unwrap();
        state
            .test_leases
            .confirm_workloads_retired("run1")
            .await
            .unwrap();
        let receipt = super::super::authority::RegistryRetirement {
            lease_id: "run1".into(),
            repository: repository.into(),
        };
        let mut retire = Box::pin(state.retire_registry_repository(&receipt));
        assert!(futures_util::poll!(retire.as_mut()).is_pending());
        let (peer, server) = serve_peer_body(b"valid".to_vec()).await;
        let plan = super::super::p2p::DownloadPlan {
            fetches: vec![super::super::p2p::LayerFetch {
                digest: compute_sha256(b"valid"),
                peer: peer.clone(),
            }],
            unavailable: vec![],
        };
        // A pull stuck behind the queued cleanup never finishes: hang guards
        // only, on the test and on the peer's idle limit (#2955).
        tokio::time::timeout(
            PICKLE_HANG_GUARD,
            super::super::p2p::pull_layers_parallel(
                plan,
                repository,
                &ManifestCatalog::default(),
                &[peer],
                &state,
                &access,
                &reqwest::Client::new(),
                1,
                idle_limits(PICKLE_HANG_GUARD),
            ),
        )
        .await
        .expect("already-admitted pulls must reuse their guard behind a queued cleanup")
        .unwrap();
        drop(access);
        retire.await.unwrap();
        assert!(state.test_leases.get("run1").await.unwrap().repositories[repository].is_empty());
        server.abort();
        let _ = server.await;
    }

    /// A peer that serves `chunks`, one every `gap`, then either ends the
    /// body or, with `stall`, holds the connection open sending nothing.
    async fn serve_paced_peer(
        chunks: Vec<axum::body::Bytes>,
        gap: std::time::Duration,
        stall: bool,
    ) -> (super::super::replication::Peer, tokio::task::JoinHandle<()>) {
        use futures_util::StreamExt as _;
        let app = Router::new().fallback(axum::routing::get(move || {
            let chunks = chunks.clone();
            async move {
                let paced = futures_util::stream::iter(chunks).then(move |chunk| async move {
                    tokio::time::sleep(gap).await;
                    Ok::<_, std::io::Error>(chunk)
                });
                let tail = futures_util::stream::once(async move {
                    if stall {
                        std::future::pending::<()>().await;
                    }
                    Ok::<_, std::io::Error>(axum::body::Bytes::new())
                });
                Body::from_stream(paced.chain(tail))
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let peer = super::super::replication::Peer {
            node_id: 2,
            base_url: format!("http://{}", listener.local_addr().unwrap()),
        };
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (peer, server)
    }

    /// The production limits with a test's idle timeout.
    fn idle_limits(idle: std::time::Duration) -> super::super::pull::PeerTransferLimits {
        super::super::pull::PeerTransferLimits {
            idle,
            ..Default::default()
        }
    }

    // The paced-peer tests keep the peer's gaps small against a much longer
    // limit, so a host that stalls a test for a second can't fail it: each
    // test's verdict only flips if the limit it guards stops working
    // (#2955; these used 50 ms gaps against a 250 ms idle limit).

    #[tokio::test]
    async fn steady_slow_peer_finishes_a_blob_that_outlasts_the_idle_timeout() {
        // #2773: a pull used to have to finish the whole blob inside one
        // fixed deadline. Here the transfer takes one and a half idle
        // windows, but bytes never stop for longer than a 20 ms gap, so it
        // must complete. The production floor's 30 s grace keeps the floor
        // out of it.
        let (state, _directory) = test_state();
        let chunks: Vec<axum::body::Bytes> = (0..150u8)
            .map(|index| axum::body::Bytes::from(vec![index; 4096]))
            .collect();
        let whole: Vec<u8> = chunks.iter().flat_map(|chunk| chunk.to_vec()).collect();
        let digest = compute_sha256(&whole);
        let (peer, server) =
            serve_paced_peer(chunks, std::time::Duration::from_millis(20), false).await;
        let limits = idle_limits(std::time::Duration::from_secs(2));
        let started = std::time::Instant::now();
        tokio::time::timeout(
            PICKLE_HANG_GUARD,
            state.pull_peer_blob(&peer, "ordinary", &digest, &reqwest::Client::new(), limits),
        )
        .await
        .expect("the pull finished")
        .unwrap();
        assert!(
            started.elapsed() > limits.idle,
            "the transfer must outlast the idle timeout to prove anything: {:?}",
            started.elapsed()
        );
        assert_eq!(state.store.read_blob(&digest).unwrap(), whole);
        server.abort();
        let _ = server.await;
    }

    #[tokio::test]
    async fn peer_that_stalls_mid_blob_fails_within_the_idle_timeout() {
        // The production floor's 30 s grace keeps the floor out of it, so
        // only the idle limit can end this pull before the hang guard.
        let (state, directory) = test_state();
        let chunks = vec![axum::body::Bytes::from(vec![7u8; 4096]); 2];
        let (peer, server) =
            serve_paced_peer(chunks, std::time::Duration::from_millis(10), true).await;
        let limits = idle_limits(std::time::Duration::from_secs(1));
        let started = std::time::Instant::now();
        let error = tokio::time::timeout(
            PICKLE_HANG_GUARD,
            state.pull_peer_blob(
                &peer,
                "ordinary",
                &compute_sha256(b"never arrives"),
                &reqwest::Client::new(),
                limits,
            ),
        )
        .await
        .expect("the stalled pull gave up before the hang guard")
        .unwrap_err();
        let elapsed = started.elapsed();
        assert!(error.to_string().contains("no bytes for"), "{error}");
        assert!(elapsed >= limits.idle, "{elapsed:?}");
        assert!(elapsed < limits.idle * 10, "{elapsed:?}");
        assert_eq!(
            std::fs::read_dir(directory.path().join("uploads"))
                .unwrap()
                .count(),
            0
        );
        server.abort();
        let _ = server.await;
    }

    #[tokio::test]
    async fn peer_trickling_below_the_throughput_floor_fails() {
        // One byte every 200 ms never trips the 30 s idle timeout, but at
        // 5 B/s it is far below the 2,000 B/s floor, so the pull gives up
        // soon after the one-second grace instead of holding a fetch slot.
        //
        // The floor only judges the peer while the pull waits for it: a
        // byte already waiting always wins (#3110). Under heavy host load
        // this pull once spent about 30 ms on each byte, longer than the
        // old 20 ms gap, so it never waited, drained the whole body and
        // failed on the digest instead. So the gap is ten times the worst
        // per-byte cost seen, and after 20 bytes the peer goes silent: by
        // then the pull must wait on the peer, and the floor, far sooner
        // than the idle timeout, ends it however slow this host is.
        let (state, directory) = test_state();
        let chunks = vec![axum::body::Bytes::from_static(b"x"); 20];
        let (peer, server) =
            serve_paced_peer(chunks, std::time::Duration::from_millis(200), true).await;
        let limits = super::super::pull::PeerTransferLimits {
            idle: std::time::Duration::from_secs(30),
            min_bytes_per_second: 2_000,
            floor_grace: std::time::Duration::from_secs(1),
        };
        let started = std::time::Instant::now();
        let error = tokio::time::timeout(
            PICKLE_HANG_GUARD,
            state.pull_peer_blob(
                &peer,
                "ordinary",
                &compute_sha256(b"never arrives"),
                &reqwest::Client::new(),
                limits,
            ),
        )
        .await
        .expect("the trickle was cut before the hang guard")
        .unwrap_err();
        let elapsed = started.elapsed();
        assert!(error.to_string().contains("throughput floor"), "{error}");
        assert!(elapsed >= limits.floor_grace, "{elapsed:?}");
        assert!(
            elapsed < limits.idle / 2,
            "the floor, not the idle timeout, stopped it: {elapsed:?}"
        );
        assert_eq!(
            std::fs::read_dir(directory.path().join("uploads"))
                .unwrap()
                .count(),
            0
        );
        server.abort();
        let _ = server.await;
    }

    #[tokio::test]
    async fn peer_pull_stalled_body_expires_and_retires_its_upload() {
        let (state, directory) = test_state();
        let app = Router::new().fallback(axum::routing::get(|| async {
            Body::from_stream(futures_util::stream::pending::<
                Result<axum::body::Bytes, std::io::Error>,
            >())
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let peer = super::super::replication::Peer {
            node_id: 2,
            base_url: format!("http://{}", listener.local_addr().unwrap()),
        };
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let error = state
            .pull_peer_blob(
                &peer,
                "ordinary",
                &compute_sha256(b"valid"),
                &reqwest::Client::new(),
                idle_limits(std::time::Duration::from_millis(150)),
            )
            .await
            .unwrap_err();
        assert!(error.to_string().contains("timed out"), "{error}");
        assert_eq!(
            std::fs::read_dir(directory.path().join("uploads"))
                .unwrap()
                .count(),
            0
        );
        server.abort();
        let _ = server.await;
    }

    #[tokio::test]
    async fn cancelled_peer_pull_keeps_its_temporary_upload_owned() {
        use futures_util::StreamExt as _;
        let (state, directory) = test_state();
        let release = Arc::new(tokio::sync::Notify::new());
        let released = release.clone();
        let digest = compute_sha256(b"first-last");
        let app = Router::new().route(
            &format!("/v2/ordinary/blobs/{}", digest.as_str()),
            axum::routing::get(move || {
                let release = released.clone();
                async move {
                    Body::from_stream(
                        futures_util::stream::iter([Ok::<_, std::io::Error>(
                            axum::body::Bytes::from_static(b"first-"),
                        )])
                        .chain(futures_util::stream::once(async move {
                            release.notified().await;
                            Ok::<_, std::io::Error>(axum::body::Bytes::from_static(b"last"))
                        })),
                    )
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let peer = super::super::replication::Peer {
            node_id: 2,
            base_url: format!("http://{}", listener.local_addr().unwrap()),
        };
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let owner = state.clone();
        let requested = digest.clone();
        let caller = tokio::spawn(async move {
            owner
                .pull_peer_blob(
                    &peer,
                    "ordinary",
                    &requested,
                    &reqwest::Client::new(),
                    // The body is held until the test releases it (#2955).
                    idle_limits(PICKLE_HANG_GUARD),
                )
                .await
        });
        let uploads = directory.path().join("uploads");
        let id = tokio::time::timeout(PICKLE_HANG_GUARD, async {
            loop {
                if let Ok(entries) = std::fs::read_dir(&uploads) {
                    for entry in entries.flatten() {
                        if entry.metadata().unwrap().len() == 6 {
                            return entry.file_name().to_str().unwrap().to_owned();
                        }
                    }
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        assert!(
            state
                .sessions
                .is_active(&id, std::time::SystemTime::now())
                .await,
            "a peer temporary file must have an upload owner before bytes arrive"
        );
        caller.abort();
        assert!(caller.await.unwrap_err().is_cancelled());
        release.notify_one();
        tokio::time::timeout(PICKLE_HANG_GUARD, async {
            while !state.store.has_blob(&digest)
                || state
                    .sessions
                    .is_active(&id, std::time::SystemTime::now())
                    .await
            {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(state.store.read_blob(&digest).unwrap(), b"first-last");
        assert_eq!(std::fs::read_dir(&uploads).unwrap().count(), 0);
        server.abort();
        let _ = server.await;
    }

    #[tokio::test]
    async fn test_repository_upload_requires_an_authenticated_lease_before_creating_files() {
        let (state, _directory) = test_state();
        let store = state.store.clone();
        let response = router(state)
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri("/v2/rbtest-unowned/web/blobs/uploads/")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let uploads = store.base_dir().join("uploads");
        assert!(!uploads.exists() || std::fs::read_dir(uploads).unwrap().count() == 0);
    }

    async fn leased_registry_state() -> (
        PickleState,
        crate::process_scratch::ScratchDir,
        String,
        String,
    ) {
        use crate::sesame::{
            auth, token,
            types::{ApiRole, TokenScope},
        };
        let (mut state, directory) = test_state();
        let owner =
            token::create_token("publisher", ApiRole::Deployer, TokenScope::default(), None)
                .unwrap();
        let other =
            token::create_token("publisher", ApiRole::Deployer, TokenScope::default(), None)
                .unwrap();
        let principal =
            auth::authenticate(&owner.plaintext, std::slice::from_ref(&owner.token)).unwrap();
        let tokens = auth::new_token_store();
        *tokens.write().await = vec![owner.token, other.token];
        state.auth = Some(auth::AuthState::new(tokens, Some("internal".into())));
        state.allow_unauthenticated_bootstrap = false;
        state.persist_path = Some(directory.path().join("catalog.json"));
        let now = crate::testkit::lease::now_unix_millis();
        state
            .test_leases
            .create(
                crate::testkit::lease::TestLease::new(
                    "run1".into(),
                    principal.principal_id,
                    "publisher".into(),
                    "rbtest-run1".into(),
                    now,
                    now + 60_000,
                )
                .unwrap(),
            )
            .await
            .unwrap();
        (state, directory, owner.plaintext, other.plaintext)
    }

    fn lease_request(
        method: &str,
        path: &str,
        bearer: &str,
        lease: Option<&str>,
        body: Vec<u8>,
    ) -> axum::http::Request<Body> {
        let mut request = axum::http::Request::builder()
            .method(method)
            .uri(path)
            .header("authorization", format!("Bearer {bearer}"))
            .header("content-type", "application/vnd.oci.image.manifest.v1+json");
        if let Some(lease) = lease {
            request = request.header("x-reliaburger-test-lease", lease);
        }
        request.body(Body::from(body)).unwrap()
    }

    #[tokio::test]
    async fn leased_registry_uploads_require_exact_owner_and_wait_for_workload_retirement() {
        let (state, directory, owner, other) = leased_registry_state().await;
        let app = router(state.clone());
        let repository = "rbtest-run1/web";
        let initiate = "/v2/rbtest-run1/web/blobs/uploads/";
        for (bearer, lease) in [
            (&other, Some("run1")),
            (&owner, None),
            (&owner, Some("missing")),
            (&owner, Some("")),
        ] {
            assert_eq!(
                app.clone()
                    .oneshot(lease_request("POST", initiate, bearer, lease, vec![]))
                    .await
                    .unwrap()
                    .status(),
                StatusCode::FORBIDDEN
            );
        }
        assert_eq!(
            app.clone()
                .oneshot(lease_request(
                    "POST",
                    "/v2/ordinary/blobs/uploads/",
                    &owner,
                    Some("run1"),
                    vec![]
                ))
                .await
                .unwrap()
                .status(),
            StatusCode::FORBIDDEN
        );
        assert!(
            state
                .test_leases
                .get("run1")
                .await
                .unwrap()
                .repositories
                .is_empty()
        );
        let response = app
            .clone()
            .oneshot(lease_request(
                "POST",
                initiate,
                &owner,
                Some("run1"),
                vec![],
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        let location = response.headers()["location"].to_str().unwrap().to_owned();
        let id = response.headers()["docker-upload-uuid"]
            .to_str()
            .unwrap()
            .to_owned();
        assert_eq!(
            ManifestCatalog::load_from(&directory.path().join("catalog.json"))
                .unwrap()
                .repository_owners[repository],
            "run1"
        );
        assert_eq!(
            state.test_leases.get("run1").await.unwrap().repositories[repository],
            std::collections::BTreeSet::from([state.node_raft_id])
        );
        assert_eq!(
            app.clone()
                .oneshot(lease_request(
                    "PATCH",
                    &location,
                    &owner,
                    Some("run1"),
                    b"partial".to_vec()
                ))
                .await
                .unwrap()
                .status(),
            StatusCode::ACCEPTED
        );
        state.test_leases.begin_cleanup("run1", None).await.unwrap();
        state.reap_registry_leases_once().await.unwrap();
        assert_eq!(
            state.store.upload_size(&id).await.unwrap(),
            7,
            "Cleaning alone cannot delete an image still used by workloads"
        );
        assert_eq!(
            app.clone()
                .oneshot(lease_request(
                    "PATCH",
                    &location,
                    &owner,
                    Some("run1"),
                    b"late".to_vec()
                ))
                .await
                .unwrap()
                .status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            app.oneshot(lease_request("POST", initiate, "internal", None, vec![]))
                .await
                .unwrap()
                .status(),
            StatusCode::FORBIDDEN
        );
        state
            .test_leases
            .confirm_workloads_retired("run1")
            .await
            .unwrap();
        state.reap_registry_leases_once().await.unwrap();
        assert!(state.store.upload_size(&id).await.is_err());
        assert!(state.test_leases.get("run1").await.unwrap().repositories[repository].is_empty());
        assert!(
            !ManifestCatalog::load_from(&directory.path().join("catalog.json"))
                .unwrap()
                .repository_owners
                .contains_key(repository)
        );
        state.test_leases.finish_cleanup("run1").await.unwrap();
    }

    #[tokio::test]
    async fn leased_manifest_cleanup_preserves_ordinary_shared_content() {
        let (state, _directory, owner, _) = leased_registry_state().await;
        let app = router(state.clone());
        let config = compute_sha256(b"shared");
        let complete = format!(
            "/v2/rbtest-run1/web/blobs/uploads/?digest={}",
            config.as_str()
        );
        assert_eq!(
            app.clone()
                .oneshot(lease_request(
                    "POST",
                    &complete,
                    &owner,
                    Some("run1"),
                    b"shared".to_vec()
                ))
                .await
                .unwrap()
                .status(),
            StatusCode::CREATED
        );
        let body = manifest_body(&config, 6);
        let digest = compute_sha256(&body);
        for (path, lease) in [
            ("/v2/rbtest-run1/web/manifests/latest", Some("run1")),
            ("/v2/ordinary/manifests/latest", None),
        ] {
            assert_eq!(
                app.clone()
                    .oneshot(lease_request("PUT", path, &owner, lease, body.clone()))
                    .await
                    .unwrap()
                    .status(),
                StatusCode::CREATED
            );
        }
        // System replication may receive blobs, but cannot publish user manifests.
        assert_eq!(
            app.oneshot(lease_request(
                "PUT",
                "/v2/rbtest-run1/web/manifests/system",
                "internal",
                None,
                body
            ))
            .await
            .unwrap()
            .status(),
            StatusCode::FORBIDDEN
        );
        state.test_leases.begin_cleanup("run1", None).await.unwrap();
        state
            .test_leases
            .confirm_workloads_retired("run1")
            .await
            .unwrap();
        state.reap_registry_leases_once().await.unwrap();
        let catalog = state.catalog.read().await;
        assert!(
            catalog
                .get_manifest_by_tag("rbtest-run1/web", "latest")
                .is_none()
        );
        assert!(catalog.get_manifest_by_tag("ordinary", "latest").is_some());
        assert!(catalog.referenced_digest_set().contains(digest.as_str()));
        drop(catalog);
        assert!(
            state
                .collect_garbage(super::super::types::GcReport {
                    node_id: state.node_raft_id,
                    deleted_layers: vec![config.clone(), digest.clone()]
                })
                .await
                .unwrap()
                .is_empty()
        );
        assert!(state.store.has_blob(&config));
        assert!(state.store.has_blob(&digest));
        let reader = router(state.clone());
        for (repository, expected) in [
            ("rbtest-run1/web", StatusCode::NOT_FOUND),
            ("ordinary", StatusCode::OK),
        ] {
            let response = reader
                .clone()
                .oneshot(
                    axum::http::Request::get(format!(
                        "/v2/{repository}/manifests/{}",
                        digest.as_str()
                    ))
                    .body(Body::empty())
                    .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                expected,
                "digest reads must respect repository retirement"
            );
        }
    }

    #[tokio::test]
    async fn failed_registry_generation_persistence_never_creates_an_upload() {
        let (mut state, directory, owner, _) = leased_registry_state().await;
        let blocked = directory.path().join("blocked");
        std::fs::write(&blocked, b"not a directory").unwrap();
        state.persist_path = Some(blocked.join("catalog.json"));
        let response = router(state.clone())
            .oneshot(lease_request(
                "POST",
                "/v2/rbtest-run1/web/blobs/uploads/",
                &owner,
                Some("run1"),
                vec![],
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let uploads = state.store.base_dir().join("uploads");
        assert!(!uploads.exists() || std::fs::read_dir(uploads).unwrap().count() == 0);
        assert!(
            !state
                .test_leases
                .get("run1")
                .await
                .unwrap()
                .registry_retirement_confirmed()
        );
        assert!(state.catalog.read().await.repository_owners.is_empty());
    }

    #[tokio::test]
    async fn failed_registry_retirement_retains_the_receipt_for_retry() {
        let (mut state, directory, owner, _) = leased_registry_state().await;
        let response = router(state.clone())
            .oneshot(lease_request(
                "POST",
                "/v2/rbtest-run1/web/blobs/uploads/",
                &owner,
                Some("run1"),
                vec![],
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        let id = response.headers()["docker-upload-uuid"].to_str().unwrap();
        let upload = directory.path().join("uploads").join(id);
        std::fs::remove_file(&upload).unwrap();
        std::fs::create_dir(&upload).unwrap();
        state.test_leases.begin_cleanup("run1", None).await.unwrap();
        state
            .test_leases
            .confirm_workloads_retired("run1")
            .await
            .unwrap();
        assert!(state.reap_registry_leases_once().await.is_err());
        assert!(state.test_leases.finish_cleanup("run1").await.is_err());
        assert_eq!(
            state.test_leases.get("run1").await.unwrap().repositories["rbtest-run1/web"],
            std::collections::BTreeSet::from([state.node_raft_id])
        );
        std::fs::remove_dir(upload).unwrap();
        let blocked = directory.path().join("blocked");
        std::fs::write(&blocked, b"not a directory").unwrap();
        state.persist_path = Some(blocked.join("catalog.json"));
        assert!(state.reap_registry_leases_once().await.is_err());
        assert_eq!(
            state.catalog.read().await.repository_owners["rbtest-run1/web"],
            "run1"
        );
        assert!(state.test_leases.finish_cleanup("run1").await.is_err());
        state.persist_path = Some(directory.path().join("catalog.json"));
        state.reap_registry_leases_once().await.unwrap();
        state.test_leases.finish_cleanup("run1").await.unwrap();
    }

    #[tokio::test]
    async fn cancelled_upload_creation_remains_owned_until_registration_and_cleanup() {
        let (state, directory, owner, _) = leased_registry_state().await;
        let paused = state.sessions.pause_registration().await;
        let app = router(state.clone());
        let upload = tokio::spawn(async move {
            app.oneshot(lease_request(
                "POST",
                "/v2/rbtest-run1/web/blobs/uploads/",
                &owner,
                Some("run1"),
                vec![],
            ))
            .await
        });
        let uploads = directory.path().join("uploads");
        tokio::time::timeout(PICKLE_HANG_GUARD, async {
            loop {
                if uploads.exists() && std::fs::read_dir(&uploads).unwrap().count() == 1 {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        upload.abort();
        assert!(upload.await.unwrap_err().is_cancelled());
        state.test_leases.begin_cleanup("run1", None).await.unwrap();
        state
            .test_leases
            .confirm_workloads_retired("run1")
            .await
            .unwrap();
        let mut cleanup = Box::pin(state.reap_registry_leases_once());
        assert!(
            futures_util::poll!(cleanup.as_mut()).is_pending(),
            "unregistered creation still holds repository ownership"
        );
        drop(paused);
        tokio::time::timeout(PICKLE_HANG_GUARD, cleanup)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(std::fs::read_dir(&uploads).unwrap().count(), 0);
        assert!(
            state
                .test_leases
                .get("run1")
                .await
                .unwrap()
                .registry_retirement_confirmed()
        );
    }

    #[tokio::test]
    async fn standalone_manifest_commit_rechecks_cleanup_after_writer_admission() {
        let (state, _directory, owner, _) = leased_registry_state().await;
        let headers = lease_request("POST", "/", &owner, Some("run1"), vec![])
            .headers()
            .clone();
        let principal = state
            .authorise_write(&headers, "rbtest-run1/web", RepositoryAccess::WriteManifest)
            .await
            .unwrap();
        let access = state
            .authorise_repository("rbtest-run1/web", &headers, principal.as_ref())
            .await
            .unwrap();
        state.test_leases.begin_cleanup("run1", None).await.unwrap();
        let digest = compute_sha256(b"content");
        state.store.write_blob(b"content", &digest).unwrap();
        let manifest = ImageManifest {
            digest: digest.clone(),
            config: LayerDescriptor {
                digest,
                size: 7,
                media_type: "config".into(),
                platform: None,
            },
            layers: vec![],
            repository: "rbtest-run1/web".into(),
            tags: Default::default(),
            total_size: 7,
            pushed_at: std::time::SystemTime::now(),
            pushed_by: state.node_raft_id,
            signature: None,
        };
        assert!(matches!(
            record_commit_with_access(&state, manifest, "late".into(), &access).await,
            Err(super::super::types::PickleError::LeaseDenied(_))
        ));
        assert!(state.catalog.read().await.manifests.is_empty());
    }

    #[tokio::test]
    async fn a_busy_registry_writer_does_not_starve_other_repository_retirements() {
        let (state, _directory, owner, _) = leased_registry_state().await;
        let headers = lease_request("POST", "/", &owner, Some("run1"), vec![])
            .headers()
            .clone();
        let principal = state
            .authorise_write(&headers, "rbtest-run1/a", RepositoryAccess::WriteBlob)
            .await
            .unwrap();
        let busy = state
            .authorise_repository("rbtest-run1/a", &headers, principal.as_ref())
            .await
            .unwrap();
        let response = router(state.clone())
            .oneshot(lease_request(
                "POST",
                "/v2/rbtest-run1/z/blobs/uploads/",
                &owner,
                Some("run1"),
                vec![],
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        let id = response.headers()["docker-upload-uuid"].to_str().unwrap();
        state.test_leases.begin_cleanup("run1", None).await.unwrap();
        state
            .test_leases
            .confirm_workloads_retired("run1")
            .await
            .unwrap();
        let mut cleanup = Box::pin(state.reap_registry_leases_once());
        tokio::time::pause();
        assert!(futures_util::poll!(cleanup.as_mut()).is_pending());
        tokio::time::advance(std::time::Duration::from_secs(5)).await;
        tokio::time::resume();
        assert!(cleanup.await.is_err());
        let lease = state.test_leases.get("run1").await.unwrap();
        assert!(!lease.repositories["rbtest-run1/a"].is_empty());
        assert!(lease.repositories["rbtest-run1/z"].is_empty());
        assert!(state.store.upload_size(id).await.is_err());
        drop(busy);
        state.reap_registry_leases_once().await.unwrap();
        state.test_leases.finish_cleanup("run1").await.unwrap();
    }

    /// #2539: a standalone registry runs tag retention against its own
    /// catalogue, persists the result, and keeps a tag an image running on
    /// this node names.
    #[tokio::test]
    async fn standalone_tag_retention_keeps_the_newest_and_what_runs_here() {
        let (mut state, dir) = test_state();
        let catalogue_path = dir.path().join("catalog.json");
        state.persist_path = Some(catalogue_path.clone());
        {
            let mut catalog = state.catalog.write().await;
            for n in 1..=3u64 {
                let digest = compute_sha256(format!("image {n}").as_bytes());
                catalog.apply_manifest_commit(&ManifestCommit {
                    observed_gc_generation: 0,
                    manifest: ImageManifest {
                        digest: digest.clone(),
                        config: LayerDescriptor {
                            digest,
                            size: 7,
                            media_type: "config".into(),
                            platform: None,
                        },
                        layers: vec![],
                        repository: "web".into(),
                        tags: Default::default(),
                        total_size: 7,
                        pushed_at: std::time::UNIX_EPOCH + std::time::Duration::from_secs(n),
                        pushed_by: 1,
                        signature: None,
                    },
                    tag: format!("v{n}"),
                    holder_nodes: std::collections::BTreeSet::from([1]),
                });
            }
        }
        let active = std::collections::HashSet::from(["web:v1".to_string()]);
        let pruned = state
            .prune_tags(10_000, std::num::NonZeroU32::MIN, &active)
            .await
            .unwrap();
        let pruned: Vec<&str> = pruned.iter().map(|prune| prune.tag.as_str()).collect();
        assert_eq!(pruned, vec!["v2"]);
        assert_eq!(
            state.catalog.read().await.tags_for_repository("web"),
            vec!["v1", "v3"]
        );
        let persisted = ManifestCatalog::load_from(&catalogue_path).unwrap();
        assert_eq!(persisted.tags_for_repository("web"), vec!["v1", "v3"]);
    }

    #[tokio::test]
    async fn upload_session_cannot_be_written_through_a_different_repository() {
        let (state, _dir) = test_state();
        let id = state.store.initiate_upload().await.unwrap();
        state
            .sessions
            .register(&id, "team-a/web", None, std::time::SystemTime::now())
            .await;
        let store = Arc::clone(&state.store);
        let app = router(state);
        let request = axum::http::Request::builder()
            .method("PATCH")
            .uri(format!("/v2/team-b/web/blobs/uploads/{id}"))
            .body(Body::from("unwanted"))
            .unwrap();
        assert_eq!(
            app.oneshot(request).await.unwrap().status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(store.upload_size(&id).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn upload_session_belongs_to_the_exact_authenticated_credential() {
        use crate::sesame::{
            auth, token,
            types::{ApiRole, TokenScope},
        };
        let (mut state, _directory) = test_state();
        // Reusing the human-readable token name must not inherit ownership.
        let alice =
            token::create_token("publisher", ApiRole::Deployer, TokenScope::default(), None)
                .unwrap();
        let bob = token::create_token("publisher", ApiRole::Deployer, TokenScope::default(), None)
            .unwrap();
        let tokens = auth::new_token_store();
        *tokens.write().await = vec![alice.token.clone(), bob.token.clone()];
        state.auth = Some(auth::AuthState::new(
            tokens.clone(),
            Some("internal".into()),
        ));
        state.allow_unauthenticated_bootstrap = false;
        let store = state.store.clone();
        let app = router(state);
        let request = |method: &str, uri: &str, bearer: &str, data: &'static str| {
            axum::http::Request::builder()
                .method(method)
                .uri(uri)
                .header("authorization", format!("Bearer {bearer}"))
                .body(Body::from(data))
                .unwrap()
        };
        let response = app
            .clone()
            .oneshot(request(
                "POST",
                "/v2/team/web/blobs/uploads/",
                &alice.plaintext,
                "",
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        let location = response.headers()["location"].to_str().unwrap().to_owned();
        let id = response.headers()["docker-upload-uuid"]
            .to_str()
            .unwrap()
            .to_owned();
        let digest = compute_sha256(b"owned");
        let complete = format!("{location}?digest={}", digest.as_str());
        for bearer in [&bob.plaintext, "internal"] {
            for (method, uri) in [("PATCH", &location), ("PUT", &complete)] {
                let response = app
                    .clone()
                    .oneshot(request(method, uri, bearer, "owned"))
                    .await
                    .unwrap();
                assert_eq!(
                    response.status(),
                    StatusCode::BAD_REQUEST,
                    "{method} must refuse another principal"
                );
                assert_eq!(store.upload_size(&id).await.unwrap(), 0);
                assert!(!store.has_blob(&digest));
            }
        }
        *tokens.write().await = vec![bob.token];
        assert_eq!(
            app.clone()
                .oneshot(request("PATCH", &location, &alice.plaintext, "owned"))
                .await
                .unwrap()
                .status(),
            StatusCode::UNAUTHORIZED
        );
        tokens.write().await.push(alice.token);
        assert_eq!(
            app.clone()
                .oneshot(request("PATCH", &location, &alice.plaintext, "owned"))
                .await
                .unwrap()
                .status(),
            StatusCode::ACCEPTED
        );
        assert_eq!(
            app.oneshot(request("PUT", &complete, &alice.plaintext, ""))
                .await
                .unwrap()
                .status(),
            StatusCode::CREATED
        );
        assert_eq!(store.read_blob(&digest).unwrap(), b"owned");
    }

    #[tokio::test]
    async fn expired_upload_cannot_be_completed() {
        let (state, _dir) = test_state();
        let id = state.store.initiate_upload().await.unwrap();
        state
            .sessions
            .register(&id, "web", None, std::time::SystemTime::UNIX_EPOCH)
            .await;
        let digest = compute_sha256(b"data");
        let request = axum::http::Request::builder()
            .method("PUT")
            .uri(format!(
                "/v2/web/blobs/uploads/{id}?digest={}",
                digest.as_str()
            ))
            .body(Body::from("data"))
            .unwrap();
        let store = Arc::clone(&state.store);
        assert_eq!(
            router(state).oneshot(request).await.unwrap().status(),
            StatusCode::BAD_REQUEST
        );
        assert!(!store.has_blob(&digest));
    }

    #[tokio::test]
    async fn a_manifest_push_requires_a_committed_cluster_catalogue() {
        use crate::council::CouncilNode;
        use crate::council::network::{InMemoryRaftNetworkFactory, InMemoryRaftRouter};
        use crate::council::types::{CouncilConfig, CouncilNodeInfo};
        let (mut state, directory) = test_state();
        let network = InMemoryRaftRouter::new();
        let council = Arc::new(
            CouncilNode::new(
                state.node_raft_id,
                CouncilConfig::default(),
                InMemoryRaftNetworkFactory::new(state.node_raft_id, network.clone()),
                crate::council::log_store::MemLogStore::new(),
                crate::council::state_machine::CouncilStateMachine::new(),
                None,
            )
            .await
            .unwrap(),
        );
        network.register(state.node_raft_id, &council).await;
        state.council = Some(council.clone());
        state.persist_path = Some(directory.path().join("catalog.json"));
        let app = test_router(state.clone());
        let config = push_blob(&app, "ordinary", b"config").await;
        let body = manifest_body(&config, 6);
        let response = put_manifest(&app, "/v2/ordinary/manifests/latest", body.clone()).await;
        // OCI clients must receive a retryable error, not a success-class
        // response that only a custom replication header contradicts.
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(council.manifest_catalog().await.manifests.is_empty());
        assert!(state.store.has_blob(&config));
        council
            .initialize(std::collections::BTreeMap::from([(
                state.node_raft_id,
                CouncilNodeInfo {
                    addr: "127.0.0.1:19001".parse().unwrap(),
                    name: "registry".into(),
                },
            )]))
            .await
            .unwrap();
        crate::council::wait_until_leading(&council).await;
        assert_eq!(
            put_manifest(&app, "/v2/ordinary/manifests/latest", body)
                .await
                .status(),
            StatusCode::CREATED
        );
        assert!(
            council
                .manifest_catalog()
                .await
                .get_manifest_by_tag("ordinary", "latest")
                .is_some()
        );
        council.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn failed_catalogue_persistence_does_not_acknowledge_or_publish_a_manifest() {
        let (mut state, directory) = test_state();
        let blocked = directory.path().join("catalog.json");
        std::fs::create_dir(&blocked).unwrap();
        state.persist_path = Some(blocked.clone());
        let catalog = state.catalog.clone();
        let app = test_router(state);
        let config = b"config";
        let digest = push_blob(&app, "myapp", config).await;
        let body = serde_json::to_vec(&serde_json::json!({
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.manifest.v1+json",
            "config": {"digest": digest.as_str(), "size": config.len()},
            "layers": []
        }))
        .unwrap();
        let response = put_manifest(&app, "/v2/myapp/manifests/latest", body.clone()).await;
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert!(
            catalog
                .read()
                .await
                .get_manifest_by_tag("myapp", "latest")
                .is_none()
        );
        std::fs::remove_dir(&blocked).unwrap();
        let response = put_manifest(&app, "/v2/myapp/manifests/latest", body).await;
        assert_eq!(response.status(), StatusCode::CREATED);
        assert!(
            ManifestCatalog::load_from(&blocked)
                .unwrap()
                .get_manifest_by_tag("myapp", "latest")
                .is_some()
        );
    }

    fn manifest_body(config: &Digest, size: usize) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.manifest.v1+json",
            "config": {"digest": config.as_str(), "size": size},
            "layers": []
        }))
        .unwrap()
    }

    #[tokio::test]
    async fn cancelled_manifest_publication_retains_its_catalogue_guard_until_authority_replies() {
        cancelled_publication_owns_guard(false).await;
    }

    #[tokio::test]
    async fn cancelled_copy_confirmation_retains_its_catalogue_guard_until_authority_replies() {
        cancelled_publication_owns_guard(true).await;
    }

    async fn cancelled_publication_owns_guard(copy: bool) {
        use super::super::authority::{
            REGISTRY_PROPOSAL_PATH, REGISTRY_QUERY_PATH, RegistryForwarder, RegistryQueryResponse,
        };
        let (mut state, directory) = test_state();
        state.persist_path = Some(directory.path().join("catalog.json"));
        let digest = compute_sha256(b"publication");
        state.store.write_blob(b"publication", &digest).unwrap();
        let manifest = ImageManifest {
            repository: "ordinary".into(),
            digest: digest.clone(),
            tags: Default::default(),
            config: LayerDescriptor {
                digest,
                size: 11,
                media_type: "config".into(),
                platform: None,
            },
            layers: vec![],
            total_size: 11,
            pushed_by: state.node_raft_id,
            pushed_at: std::time::SystemTime::now(),
            signature: None,
        };
        if copy {
            record_commit(&state, manifest.clone(), "latest".into())
                .await
                .unwrap();
        }
        let remote_catalogue = state.catalog.read().await.clone();
        let proposed = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let seen = proposed.clone();
        let released = release.clone();
        let app = Router::new()
            .route(
                REGISTRY_QUERY_PATH,
                axum::routing::post(
                    move |Json(request): Json<super::super::authority::RegistryQueryRequest>| {
                        let catalogue = remote_catalogue.clone();
                        async move {
                            match request.query {
                                super::super::authority::RegistryQuery::Repository { .. } => {
                                    Json(RegistryQueryResponse::Repository(Box::new(catalogue)))
                                }
                                super::super::authority::RegistryQuery::GcGeneration => {
                                    Json(RegistryQueryResponse::GcGeneration(0))
                                }
                                other => panic!("unexpected query: {other:?}"),
                            }
                        }
                    },
                ),
            )
            .route(
                REGISTRY_PROPOSAL_PATH,
                axum::routing::post(
                    move |Json(proposal): Json<super::super::authority::RegistryProposal>| {
                        assert_eq!(
                            matches!(
                                proposal.mutation,
                                super::super::authority::RegistryMutation::Copy(_)
                            ),
                            copy
                        );
                        let seen = seen.clone();
                        let release = released.clone();
                        async move {
                            seen.notify_one();
                            release.notified().await;
                            Json(crate::council::CouncilResponse::Ok)
                        }
                    },
                ),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let (_tx, rx) = tokio::sync::watch::channel(crate::mustard::directory::NodeDirectory {
            leader: Some(crate::mustard::message::LeaderHint {
                node_id: crate::meat::NodeId::new("leader"),
                term: 1,
                recovery_epoch: 0,
                api_address: address,
                reporting_address: address,
            }),
            ..Default::default()
        });
        state.forwarder = Some(
            RegistryForwarder::new(
                crate::cluster::ClusterHttp::plaintext().with_bearer(Some("internal".into())),
                rx,
            )
            .against_plaintext_stand_in(),
        );
        let publisher = state.clone();
        let caller = tokio::spawn(async move {
            if copy {
                publisher
                    .confirm_image_copy("ordinary", &manifest.digest)
                    .await
                    .map(|_| ())
            } else {
                record_commit(&publisher, manifest, "latest".into()).await
            }
        });
        tokio::time::timeout(PICKLE_HANG_GUARD, proposed.notified())
            .await
            .unwrap();
        assert!(
            state.catalog.try_write().is_err(),
            "publication must own the local guard while authority is outstanding"
        );
        caller.abort();
        let _ = caller.await;
        assert!(
            state.catalog.try_write().is_err(),
            "a disconnected publisher must not release its pending transaction"
        );
        release.notify_one();
        let completed = tokio::time::timeout(PICKLE_HANG_GUARD, state.catalog.read())
            .await
            .unwrap();
        assert!(
            completed
                .get_manifest_by_tag("ordinary", "latest")
                .is_some()
        );
        assert!(
            ManifestCatalog::load_from(&directory.path().join("catalog.json"))
                .unwrap()
                .get_manifest_by_tag("ordinary", "latest")
                .is_some()
        );
        server.abort();
        let _ = server.await;
    }

    /// A fake registry leader that answers GC-generation queries with 0 and
    /// every publication with `reply`.
    async fn serve_registry_leader(
        reply: fn() -> Response,
    ) -> (
        super::super::authority::RegistryForwarder,
        tokio::task::JoinHandle<()>,
    ) {
        use super::super::authority::{
            REGISTRY_PROPOSAL_PATH, REGISTRY_QUERY_PATH, RegistryForwarder, RegistryQueryResponse,
        };
        let app = Router::new()
            .route(
                REGISTRY_QUERY_PATH,
                axum::routing::post(|| async { Json(RegistryQueryResponse::GcGeneration(0)) }),
            )
            .route(
                REGISTRY_PROPOSAL_PATH,
                axum::routing::post(move || async move { reply() }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let (_tx, rx) = tokio::sync::watch::channel(crate::mustard::directory::NodeDirectory {
            leader: Some(crate::mustard::message::LeaderHint {
                node_id: crate::meat::NodeId::new("leader"),
                term: 1,
                recovery_epoch: 0,
                api_address: address,
                reporting_address: address,
            }),
            ..Default::default()
        });
        let forwarder = RegistryForwarder::new(
            crate::cluster::ClusterHttp::plaintext().with_bearer(Some("internal".into())),
            rx,
        )
        .against_plaintext_stand_in();
        (forwarder, server)
    }

    /// A publication the council explicitly refuses (or declares stale) must
    /// leave the local tag where it was; otherwise the node keeps serving a
    /// digest the cluster never accepted and GC never collects its layers.
    /// A lost or failed reply is uncertain: the council may have committed,
    /// so the local catalogue keeps the publication for a retry to settle.
    #[tokio::test]
    async fn refused_publication_rolls_back_the_local_tag_but_uncertain_keeps_it() {
        let refused: fn() -> Response = || {
            (
                StatusCode::CONFLICT,
                Json(crate::council::CouncilResponse::Refused {
                    reason: "publication lost the collection race".into(),
                }),
            )
                .into_response()
        };
        let stale: fn() -> Response =
            || Json(crate::council::CouncilResponse::RegistryPublicationStale).into_response();
        let uncertain: fn() -> Response = || StatusCode::SERVICE_UNAVAILABLE.into_response();
        for (reply, rolled_back) in [(refused, true), (stale, true), (uncertain, false)] {
            let (mut state, directory) = test_state();
            let persisted = directory.path().join("catalog.json");
            state.persist_path = Some(persisted.clone());
            let manifest = |bytes: &[u8]| {
                let digest = compute_sha256(bytes);
                state.store.write_blob(bytes, &digest).unwrap();
                ImageManifest {
                    repository: "ordinary".into(),
                    digest: digest.clone(),
                    tags: Default::default(),
                    config: LayerDescriptor {
                        digest,
                        size: bytes.len() as u64,
                        media_type: "config".into(),
                        platform: None,
                    },
                    layers: vec![],
                    total_size: bytes.len() as u64,
                    pushed_by: state.node_raft_id,
                    pushed_at: std::time::SystemTime::now(),
                    signature: None,
                }
            };
            let original = manifest(b"original");
            let replacement = manifest(b"replacement");
            record_commit(&state, original.clone(), "latest".into())
                .await
                .unwrap();

            let (forwarder, server) = serve_registry_leader(reply).await;
            state.forwarder = Some(forwarder);
            assert!(
                record_commit(&state, replacement.clone(), "latest".into())
                    .await
                    .is_err()
            );

            let expected = if rolled_back {
                &original.digest
            } else {
                &replacement.digest
            };
            let local = state.catalog.read().await.clone();
            let on_disk = ManifestCatalog::load_from(&persisted).unwrap();
            for catalog in [&local, &on_disk] {
                assert_eq!(
                    &catalog
                        .get_manifest_by_tag("ordinary", "latest")
                        .unwrap()
                        .digest,
                    expected
                );
                assert_eq!(
                    catalog
                        .get_repository_manifest("ordinary", replacement.digest.as_str())
                        .is_some(),
                    !rolled_back
                );
            }
            server.abort();
            let _ = server.await;
        }
    }

    #[tokio::test]
    async fn gc_owns_the_catalogue_before_arbitration_and_through_caller_cancellation() {
        use super::super::authority::{
            REGISTRY_PROPOSAL_PATH, RegistryForwarder, RegistryMutation, RegistryProposal,
        };
        let (mut state, _directory) = test_state();
        let digest = compute_sha256(b"collectable");
        state.store.write_blob(b"collectable", &digest).unwrap();
        let proposed = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let seen = proposed.clone();
        let released = release.clone();
        let app = Router::new().route(
            REGISTRY_PROPOSAL_PATH,
            axum::routing::post(move |Json(request): Json<RegistryProposal>| {
                let seen = seen.clone();
                let release = released.clone();
                async move {
                    let RegistryMutation::GarbageCollection(report) = request.mutation else {
                        panic!("unexpected proposal");
                    };
                    seen.notify_one();
                    release.notified().await;
                    Json(crate::council::CouncilResponse::GcApproved {
                        approved: report.deleted_layers,
                    })
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let (_tx, rx) = tokio::sync::watch::channel(crate::mustard::directory::NodeDirectory {
            leader: Some(crate::mustard::message::LeaderHint {
                node_id: crate::meat::NodeId::new("leader"),
                term: 1,
                recovery_epoch: 0,
                api_address: address,
                reporting_address: address,
            }),
            ..Default::default()
        });
        state.forwarder = Some(
            RegistryForwarder::new(
                crate::cluster::ClusterHttp::plaintext().with_bearer(Some("internal".into())),
                rx,
            )
            .against_plaintext_stand_in(),
        );
        let gate = state.catalog.write().await;
        let owner = state.clone();
        let collected = digest.clone();
        let caller = tokio::spawn(async move {
            owner
                .collect_garbage(super::super::types::GcReport {
                    node_id: owner.node_raft_id,
                    deleted_layers: vec![collected],
                })
                .await
        });
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(150), proposed.notified())
                .await
                .is_err(),
            "GC must not request approval while another transaction owns its catalogue"
        );
        drop(gate);
        tokio::time::timeout(PICKLE_HANG_GUARD, proposed.notified())
            .await
            .unwrap();
        assert!(state.catalog.try_write().is_err());
        caller.abort();
        let _ = caller.await;
        assert!(
            state.catalog.try_write().is_err(),
            "cancelling the caller must not release physical transaction ownership"
        );
        release.notify_one();
        let _finished = tokio::time::timeout(PICKLE_HANG_GUARD, state.catalog.write())
            .await
            .unwrap();
        assert!(!state.store.has_blob(&digest));
        server.abort();
        let _ = server.await;
    }

    #[tokio::test]
    async fn garbage_collection_persistence_failure_retains_blobs_until_retry() {
        let (mut state, directory) = test_state();
        let blocked = directory.path().join("catalog.json");
        std::fs::create_dir(&blocked).unwrap();
        state.persist_path = Some(blocked.clone());
        let digest = compute_sha256(b"orphan");
        state.store.write_blob(b"orphan", &digest).unwrap();
        let report = super::super::types::GcReport {
            node_id: state.node_raft_id,
            deleted_layers: vec![digest.clone()],
        };
        assert!(state.collect_garbage(report.clone()).await.is_err());
        assert!(state.store.has_blob(&digest));
        std::fs::remove_dir(&blocked).unwrap();
        assert_eq!(
            state.collect_garbage(report).await.unwrap(),
            vec![digest.clone()]
        );
        assert!(!state.store.has_blob(&digest));
        assert!(
            ManifestCatalog::load_from(&blocked)
                .unwrap()
                .manifests
                .is_empty()
        );
    }

    #[tokio::test]
    async fn garbage_collection_retries_failed_deletion_after_reloading_its_decision() {
        let (mut state, directory) = test_state();
        let path = directory.path().join("catalog.json");
        state.persist_path = Some(path.clone());
        let digest = compute_sha256(b"extra");
        let blob = state.store.blob_path(&digest);
        // A directory at the blob path deterministically refuses file deletion,
        // including when privileged qualification runs as root.
        std::fs::create_dir_all(&blob).unwrap();
        state.catalog.write().await.apply_update_locations(
            &super::super::types::UpdateLayerLocations {
                updates: vec![(
                    digest.clone(),
                    std::collections::BTreeSet::from([state.node_raft_id, 99]),
                )],
            },
        );
        let report = super::super::types::GcReport {
            node_id: state.node_raft_id,
            deleted_layers: vec![digest.clone()],
        };
        assert!(
            state
                .collect_garbage(report.clone())
                .await
                .unwrap()
                .is_empty()
        );
        state.catalog = Arc::new(RwLock::new(ManifestCatalog::load_from(&path).unwrap()));
        assert_eq!(
            state.catalog.read().await.layer_holders(digest.as_str()),
            std::collections::BTreeSet::from([99])
        );
        std::fs::remove_dir(&blob).unwrap();
        state.store.write_blob(b"extra", &digest).unwrap();
        assert_eq!(
            state.collect_garbage(report).await.unwrap(),
            vec![digest.clone()]
        );
        assert!(!state.store.has_blob(&digest));
    }

    #[tokio::test]
    async fn push_rechecks_blobs_after_waiting_for_garbage_collection() {
        let (mut state, directory) = test_state();
        state.persist_path = Some(directory.path().join("catalog.json"));
        let app = test_router(state.clone());
        let config = push_blob(&app, "myapp", b"config").await;
        let body = manifest_body(&config, 6);
        let manifest = compute_sha256(&body);
        let guard = state.catalog.write().await;
        let mut gc = Box::pin(state.collect_garbage(super::super::types::GcReport {
            node_id: state.node_raft_id,
            deleted_layers: vec![config.clone()],
        }));
        assert!(futures_util::poll!(gc.as_mut()).is_pending());
        let push =
            tokio::spawn(
                async move { put_manifest(&app, "/v2/myapp/manifests/latest", body).await },
            );
        tokio::time::timeout(PICKLE_HANG_GUARD, async {
            while !state.store.has_blob(&manifest) {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        // The HTTP path has validated and stored the manifest. FIFO lock
        // admission lets already-queued GC finish before its catalogue commit.
        drop(guard);
        assert_eq!(gc.await.unwrap(), vec![config]);
        assert_eq!(
            push.await.unwrap().status(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
        assert!(
            state
                .catalog
                .read()
                .await
                .get_manifest_by_tag("myapp", "latest")
                .is_none()
        );
    }

    #[tokio::test]
    async fn stale_collection_report_preserves_a_committed_manifest_and_shared_config() {
        let (state, _directory) = test_state();
        let app = test_router(state.clone());
        let config = push_blob(&app, "ordinary", b"shared").await;
        let body = manifest_body(&config, 6);
        let manifest = compute_sha256(&body);
        assert_eq!(
            put_manifest(&app, "/v2/ordinary/manifests/latest", body)
                .await
                .status(),
            StatusCode::CREATED
        );
        let deleted = state
            .collect_garbage(super::super::types::GcReport {
                node_id: state.node_raft_id,
                deleted_layers: vec![config.clone(), manifest.clone()],
            })
            .await
            .unwrap();
        assert!(deleted.is_empty());
        assert!(state.store.has_blob(&config));
        assert!(state.store.has_blob(&manifest));
    }

    #[tokio::test]
    async fn simultaneous_pushes_leave_every_acknowledged_tag_on_disk() {
        let (mut state, directory) = test_state();
        let path = directory.path().join("catalog.json");
        state.persist_path = Some(path.clone());
        let app = test_router(state.clone());
        let config = push_blob(&app, "ordinary", b"shared").await;
        let body = manifest_body(&config, 6);
        let guard = state.catalog.write().await;
        let tasks: Vec<_> = (0..4)
            .map(|index| {
                let app = app.clone();
                let body = body.clone();
                tokio::spawn(async move {
                    put_manifest(&app, &format!("/v2/ordinary/manifests/tag-{index}"), body).await
                })
            })
            .collect();
        drop(guard);
        for task in tasks {
            assert_eq!(task.await.unwrap().status(), StatusCode::CREATED);
        }
        let reloaded = ManifestCatalog::load_from(&path).unwrap();
        for index in 0..4 {
            assert!(
                reloaded
                    .get_manifest_by_tag("ordinary", &format!("tag-{index}"))
                    .is_some()
            );
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }

    /// Not a `TempDir`: a test that drops a stalled upload leaves its
    /// `initiate_upload` blocking task running, and it created the upload
    /// file after the directory was gone, loose in $TMPDIR (#3039). The
    /// directory goes when the test process exits.
    fn test_state() -> (PickleState, crate::process_scratch::ScratchDir) {
        let dir = crate::process_scratch::ScratchDir::new();
        let store = BlobStore::new(dir.path());
        let state = PickleState {
            store: Arc::new(store),
            catalog: Arc::new(RwLock::new(ManifestCatalog::default())),
            node_raft_id: 7,
            council: None,
            forwarder: None,
            test_leases: Default::default(),
            repository_writers: Default::default(),
            persist_path: None,
            auth: None,
            require_read_auth: false,
            allow_unauthenticated_bootstrap: true,
            quota: QuotaConfig::default(),
            sessions: UploadSessions::new(super::super::registry_auth::DEFAULT_UPLOAD_TTL),
        };
        (state, dir)
    }

    fn test_router(state: PickleState) -> Router {
        router(state)
    }

    /// A state whose registry is published on a routable address and holds
    /// one ReadOnly token, so the O1 read gate is live.
    async fn read_gated_state() -> (PickleState, crate::process_scratch::ScratchDir, String) {
        let (mut state, dir) = test_state();
        let created = crate::sesame::token::create_token(
            "puller",
            crate::sesame::types::ApiRole::ReadOnly,
            crate::sesame::types::TokenScope::default(),
            None,
        )
        .unwrap();
        let tokens = crate::sesame::auth::new_token_store();
        tokens.write().await.push(created.token);
        state.auth = Some(crate::sesame::auth::AuthState::new(tokens, None));
        state.require_read_auth = true;
        (state, dir, created.plaintext)
    }

    /// O1: on a routable bind, an anonymous client could enumerate and pull
    /// every image in the cluster — including `cache/` copies of private
    /// upstreams pulled with the operator's credentials.
    #[tokio::test]
    async fn anonymous_reads_are_refused_on_a_routable_bind() {
        let (state, _dir, _token) = read_gated_state().await;
        let app = test_router(state);

        for uri in ["/v2/", "/v2/team/app/tags/list"] {
            let response = app
                .clone()
                .oneshot(
                    axum::http::Request::builder()
                        .uri(uri)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                StatusCode::UNAUTHORIZED,
                "{uri} served an anonymous client on a routable bind"
            );
        }
    }

    /// Pulling is exactly what a ReadOnly token is for, so the bar for reads
    /// is any valid token — not the Deployer that writes require.
    #[tokio::test]
    async fn a_readonly_token_may_still_pull() {
        let (state, _dir, token) = read_gated_state().await;
        let app = test_router(state);

        let response = app
            .oneshot(
                axum::http::Request::builder()
                    .uri("/v2/")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    /// The loopback default is unchanged: a local pull needs no token, which
    /// is the whole point of binding to loopback.
    #[tokio::test]
    async fn loopback_reads_stay_open() {
        let (mut state, _dir, _token) = read_gated_state().await;
        state.require_read_auth = false;
        let app = test_router(state);

        let response = app
            .oneshot(
                axum::http::Request::builder()
                    .uri("/v2/")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    // --- Standard clients: HTTP Basic over TLS -----------------------------

    /// A routable registry holding one Deployer and one ReadOnly token.
    /// Returns `(state, dir, deployer, reader)`.
    async fn standard_client_state() -> (
        PickleState,
        crate::process_scratch::ScratchDir,
        String,
        String,
    ) {
        use crate::sesame::types::{ApiRole, TokenScope};
        let (mut state, dir) = test_state();
        let deployer = crate::sesame::token::create_token(
            "ci",
            ApiRole::Deployer,
            TokenScope::default(),
            None,
        )
        .unwrap();
        let reader = crate::sesame::token::create_token(
            "puller",
            ApiRole::ReadOnly,
            TokenScope::default(),
            None,
        )
        .unwrap();
        let tokens = crate::sesame::auth::new_token_store();
        tokens.write().await.push(deployer.token);
        tokens.write().await.push(reader.token);
        state.auth = Some(crate::sesame::auth::AuthState::new(tokens, None));
        state.require_read_auth = true;
        state.allow_unauthenticated_bootstrap = false;
        (state, dir, deployer.plaintext, reader.plaintext)
    }

    fn basic(username: &str, password: &str) -> String {
        use base64::Engine;
        let encoded =
            base64::engine::general_purpose::STANDARD.encode(format!("{username}:{password}"));
        format!("Basic {encoded}")
    }

    /// Build a request, optionally as if it arrived on a TLS connection.
    fn client_request(
        method: &str,
        uri: &str,
        authorization: Option<&str>,
        over_tls: bool,
    ) -> axum::http::Request<Body> {
        let mut builder = axum::http::Request::builder().method(method).uri(uri);
        if let Some(value) = authorization {
            builder = builder.header("authorization", value);
        }
        let mut request = builder.body(Body::empty()).unwrap();
        if over_tls {
            request
                .extensions_mut()
                .insert(crate::sesame::connection::TlsTransport);
        }
        request
    }

    fn challenge(response: &Response) -> Option<String> {
        response
            .headers()
            .get("www-authenticate")
            .map(|value| value.to_str().unwrap().to_string())
    }

    #[tokio::test]
    async fn registry_reads_and_writes_authenticate_bearer_and_basic_credentials() {
        let (state, _dir, deployer, _reader) = standard_client_state().await;
        let app = test_router(state);
        for authorization in [format!("Bearer {deployer}"), basic("ci", &deployer)] {
            for (method, uri) in [("GET", "/v2/"), ("POST", "/v2/team/api/blobs/uploads/")] {
                let response = app
                    .clone()
                    .oneshot(client_request(method, uri, Some(&authorization), true))
                    .await
                    .unwrap();
                assert!(
                    response.status().is_success(),
                    "{method} {uri} with {authorization}: {}",
                    response.status()
                );
            }
        }
    }

    /// A single-member in-memory council, initialised and leading, so a
    /// test can write replicated state (a `[permission]` block) through Raft.
    async fn leading_council(node_raft_id: u64) -> Arc<crate::council::CouncilNode> {
        use crate::council::CouncilNode;
        use crate::council::network::{InMemoryRaftNetworkFactory, InMemoryRaftRouter};
        use crate::council::types::{CouncilConfig, CouncilNodeInfo};
        let network = InMemoryRaftRouter::new();
        let council = Arc::new(
            CouncilNode::new(
                node_raft_id,
                CouncilConfig::default(),
                InMemoryRaftNetworkFactory::new(node_raft_id, network.clone()),
                crate::council::log_store::MemLogStore::new(),
                crate::council::state_machine::CouncilStateMachine::new(),
                None,
            )
            .await
            .unwrap(),
        );
        network.register(node_raft_id, &council).await;
        council
            .initialize(std::collections::BTreeMap::from([(
                node_raft_id,
                CouncilNodeInfo {
                    addr: "127.0.0.1:19001".parse().unwrap(),
                    name: "registry".into(),
                },
            )]))
            .await
            .unwrap();
        crate::council::wait_until_leading(&council).await;
        council
    }

    /// #2398: a `[permission]` block narrows what a token may push, on the
    /// registry port exactly as on `/v1/build`.
    #[tokio::test]
    async fn a_push_outside_the_tokens_permission_block_is_refused() {
        let (mut state, _dir, deployer, _reader) = standard_client_state().await;
        let council = leading_council(state.node_raft_id).await;
        council
            .write(crate::council::RaftRequest::PermissionSpec {
                name: "ci".into(),
                spec: Box::new(crate::config::PermissionSpec {
                    actions: vec!["deploy".into()],
                    apps: vec!["web".into()],
                    namespaces: Some(vec!["shop".into()]),
                }),
            })
            .await
            .unwrap();
        state.council = Some(council.clone());
        let app = test_router(state);
        let bearer = format!("Bearer {deployer}");
        let refused = app
            .clone()
            .oneshot(client_request(
                "POST",
                "/v2/shop/api/blobs/uploads/",
                Some(&bearer),
                true,
            ))
            .await
            .unwrap();
        assert_eq!(refused.status(), StatusCode::FORBIDDEN);
        let body: serde_json::Value = serde_json::from_slice(&body_bytes(refused).await).unwrap();
        assert_eq!(body["errors"][0]["code"], "DENIED", "body: {body}");
        let allowed = app
            .clone()
            .oneshot(client_request(
                "POST",
                "/v2/shop/web/blobs/uploads/",
                Some(&bearer),
                true,
            ))
            .await
            .unwrap();
        assert!(allowed.status().is_success(), "{}", allowed.status());
        council.shutdown().await.unwrap();
    }

    /// The test counts the hashes, not the time: a 100 ms bound stood in
    /// for "didn't hash", and a busy host's slow router failed it (#2955).
    /// The runtime is single-threaded, so every check runs on this thread.
    #[tokio::test(flavor = "current_thread")]
    async fn malformed_registry_credentials_are_refused_before_hashing() {
        let (state, _dir, _deployer, _reader) = standard_client_state().await;
        let app = test_router(state);
        let hashes_before = crate::sesame::token::digests_on_this_thread();
        for authorization in ["Bearer invalid".to_string(), basic("ci", "invalid")] {
            for (method, uri) in [("GET", "/v2/"), ("POST", "/v2/team/api/blobs/uploads/")] {
                let response = app
                    .clone()
                    .oneshot(client_request(method, uri, Some(&authorization), true))
                    .await
                    .unwrap();
                assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
            }
        }
        assert_eq!(
            crate::sesame::token::digests_on_this_thread(),
            hashes_before,
            "malformed credentials were hashed before they were refused"
        );
        // The control: a well-formed token nobody holds is hashed, on this
        // thread, so the count above can see a hash.
        let unknown = format!("Bearer rbrg_{}", "0".repeat(64));
        let response = app
            .oneshot(client_request("GET", "/v2/", Some(&unknown), true))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert!(crate::sesame::token::digests_on_this_thread() > hashes_before);
    }

    /// `docker login` probes `GET /v2/` with the stored credential; a
    /// Deployer token as the Basic password must answer 200.
    #[tokio::test]
    async fn docker_login_probe_with_a_basic_token_over_tls_succeeds() {
        let (state, _dir, deployer, _reader) = standard_client_state().await;
        let app = test_router(state);
        let auth = basic("anyone", &deployer);
        let response = app
            .oneshot(client_request("GET", "/v2/", Some(&auth), true))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    /// Without a challenge, docker never offers the credentials it holds.
    /// An anonymous probe over TLS must say `Basic`.
    #[tokio::test]
    async fn anonymous_probe_over_tls_is_challenged_for_basic_credentials() {
        let (state, _dir, _deployer, _reader) = standard_client_state().await;
        let app = test_router(state);
        let response = app
            .oneshot(client_request("GET", "/v2/", None, true))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            challenge(&response).as_deref(),
            Some(r#"Basic realm="reliaburger""#)
        );
    }

    #[tokio::test]
    async fn deployer_token_as_basic_password_over_tls_may_push() {
        let (state, _dir, deployer, _reader) = standard_client_state().await;
        let app = test_router(state);
        let auth = basic("ci", &deployer);
        let response = app
            .oneshot(client_request(
                "POST",
                "/v2/team/api/blobs/uploads/",
                Some(&auth),
                true,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::ACCEPTED);
    }

    /// The role bar is the bearer path's, unchanged: a ReadOnly token may pull
    /// but not push, whichever envelope it arrives in.
    #[tokio::test]
    async fn readonly_token_as_basic_password_is_forbidden_to_push() {
        let (state, _dir, _deployer, reader) = standard_client_state().await;
        let app = test_router(state);
        let auth = basic("puller", &reader);
        let response = app
            .clone()
            .oneshot(client_request(
                "POST",
                "/v2/team/api/blobs/uploads/",
                Some(&auth),
                true,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let response = app
            .oneshot(client_request(
                "GET",
                "/v2/team/api/tags/list",
                Some(&auth),
                true,
            ))
            .await
            .unwrap();
        assert_ne!(response.status(), StatusCode::UNAUTHORIZED);
        assert_ne!(response.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn unknown_token_as_basic_password_is_unauthorised_and_rechallenged() {
        let (state, _dir, _deployer, _reader) = standard_client_state().await;
        let app = test_router(state);
        let auth = basic("ci", "rbrg_not_a_real_token");
        let response = app
            .oneshot(client_request(
                "POST",
                "/v2/team/api/blobs/uploads/",
                Some(&auth),
                true,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert!(challenge(&response).is_some_and(|value| value.starts_with("Basic ")));
    }

    /// The header is fixed text, computed with Python's `base64`, not with
    /// our own encoder, so a base64 release that read padding differently
    /// would fail here (#1026).
    #[test]
    fn a_basic_header_decodes_to_its_known_answer_token() {
        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::header::AUTHORIZATION,
            "Basic cmVsaWFidXJnZXI6cmJ0XzAxMjM0NTY3ODlhYmNkZWY="
                .parse()
                .unwrap(),
        );
        assert!(matches!(
            basic_credential(&headers),
            BasicCredential::Token(token) if token == "rbt_0123456789abcdef"
        ));
    }

    #[tokio::test]
    async fn malformed_basic_credentials_are_unauthorised() {
        let (state, _dir, _deployer, _reader) = standard_client_state().await;
        let app = test_router(state);
        for header in ["Basic !!!not-base64", "Basic bm9jb2xvbg=="] {
            let response = app
                .clone()
                .oneshot(client_request("GET", "/v2/", Some(header), true))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{header}");
        }
    }

    /// Basic credentials in the clear are refused even when the token is
    /// good, and even for a read the loopback listener would serve anyone.
    #[tokio::test]
    async fn basic_credentials_over_plaintext_are_refused_even_with_a_valid_token() {
        let (mut state, _dir, deployer, _reader) = standard_client_state().await;
        state.require_read_auth = false;
        let app = test_router(state);
        let auth = basic("ci", &deployer);
        for (method, uri) in [("GET", "/v2/"), ("POST", "/v2/team/api/blobs/uploads/")] {
            let response = app
                .clone()
                .oneshot(client_request(method, uri, Some(&auth), false))
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                StatusCode::UNAUTHORIZED,
                "{method} {uri}"
            );
            assert!(challenge(&response).is_none(), "{method} {uri}");
            let body = String::from_utf8(body_bytes(response).await).unwrap();
            assert!(body.contains("only accepted over TLS"), "{body}");
        }
    }

    /// A plaintext listener never invites Basic: advertising it would ask
    /// clients to send their token in the clear.
    #[tokio::test]
    async fn plaintext_refusals_carry_no_basic_challenge() {
        let (state, _dir, _deployer, _reader) = standard_client_state().await;
        let app = test_router(state);
        let response = app
            .oneshot(client_request("GET", "/v2/", None, false))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert!(challenge(&response).is_none());
    }

    /// Bearer clients (relish, peer replication) are untouched by the
    /// Basic support, over either transport.
    #[tokio::test]
    async fn bearer_tokens_keep_working_over_both_transports() {
        let (state, _dir, deployer, _reader) = standard_client_state().await;
        let app = test_router(state);
        let auth = format!("Bearer {deployer}");
        for over_tls in [false, true] {
            let response = app
                .clone()
                .oneshot(client_request(
                    "POST",
                    "/v2/team/api/blobs/uploads/",
                    Some(&auth),
                    over_tls,
                ))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::ACCEPTED, "tls={over_tls}");
        }
    }

    // --- Token scope on repositories ---------------------------------------

    /// Plaintext tokens for [`scoped_state`].
    struct ScopedTokens {
        /// Deployer scoped to namespace `team-a`.
        team_a_deployer: String,
        /// Deployer with no scope.
        deployer: String,
        /// ReadOnly scoped to namespace `team-a`.
        team_a_reader: String,
        /// ReadOnly with no scope.
        reader: String,
    }

    const SERVICE_TOKEN: &str = "rbrg_service_token_for_tests";

    /// A routable registry with scoped and unscoped tokens and a service token.
    async fn scoped_state() -> (
        PickleState,
        crate::process_scratch::ScratchDir,
        ScopedTokens,
    ) {
        use crate::sesame::types::{ApiRole, TokenScope};
        let (mut state, dir) = test_state();
        let team_a = || TokenScope {
            apps: None,
            namespaces: Some(vec!["team-a".into()]),
        };
        let tokens = crate::sesame::auth::new_token_store();
        let create = async |name: &str, role: ApiRole, scope: TokenScope| {
            let created = crate::sesame::token::create_token(name, role, scope, None).unwrap();
            tokens.write().await.push(created.token);
            created.plaintext
        };
        let plaintext = ScopedTokens {
            team_a_deployer: create("team-a-ci", ApiRole::Deployer, team_a()).await,
            deployer: create("ci", ApiRole::Deployer, TokenScope::default()).await,
            team_a_reader: create("team-a-puller", ApiRole::ReadOnly, team_a()).await,
            reader: create("puller", ApiRole::ReadOnly, TokenScope::default()).await,
        };
        state.auth = Some(crate::sesame::auth::AuthState::new(
            tokens,
            Some(SERVICE_TOKEN.to_string()),
        ));
        state.require_read_auth = true;
        state.allow_unauthenticated_bootstrap = false;
        (state, dir, plaintext)
    }

    fn with_body(
        mut request: axum::http::Request<Body>,
        body: Vec<u8>,
    ) -> axum::http::Request<Body> {
        *request.body_mut() = Body::from(body);
        request
    }

    /// Push `config` as a blob and a config-only manifest tagged `v1` into
    /// `repository`, returning the manifest PUT's status.
    async fn push_image(
        app: &Router,
        repository: &str,
        authorization: &str,
        over_tls: bool,
        config: &[u8],
    ) -> StatusCode {
        let digest = compute_sha256(config);
        let blob = app
            .clone()
            .oneshot(with_body(
                client_request(
                    "POST",
                    &format!("/v2/{repository}/blobs/uploads/?digest={}", digest.as_str()),
                    Some(authorization),
                    over_tls,
                ),
                config.to_vec(),
            ))
            .await
            .unwrap();
        if !blob.status().is_success() {
            return blob.status();
        }
        app.clone()
            .oneshot(with_body(
                client_request(
                    "PUT",
                    &format!("/v2/{repository}/manifests/v1"),
                    Some(authorization),
                    over_tls,
                ),
                manifest_body(&digest, config.len()),
            ))
            .await
            .unwrap()
            .status()
    }

    /// The bug: a Deployer scoped to one namespace could push to any
    /// repository. Now it pushes only under `<its namespace>/…`, whichever
    /// envelope carries the token.
    #[tokio::test]
    async fn namespace_scoped_deployer_pushes_only_into_its_namespace() {
        let (state, _dir, tokens) = scoped_state().await;
        let app = test_router(state);
        let envelopes = [
            (format!("Bearer {}", tokens.team_a_deployer), false),
            (format!("Bearer {}", tokens.team_a_deployer), true),
            (basic("team-a-ci", &tokens.team_a_deployer), true),
        ];
        for (index, (authorization, over_tls)) in envelopes.iter().enumerate() {
            let config = format!("{{\"envelope\":{index}}}").into_bytes();
            assert_eq!(
                push_image(&app, "team-a/web", authorization, *over_tls, &config).await,
                StatusCode::CREATED,
                "own namespace, envelope {index}"
            );
            // `team-a//web` no longer gets this far: the OCI name grammar
            // refuses it with NAME_INVALID first (#2413).
            for elsewhere in ["team-b/web", "web", "library/redis"] {
                let response = app
                    .clone()
                    .oneshot(client_request(
                        "POST",
                        &format!("/v2/{elsewhere}/blobs/uploads/"),
                        Some(authorization),
                        *over_tls,
                    ))
                    .await
                    .unwrap();
                assert_eq!(
                    response.status(),
                    StatusCode::FORBIDDEN,
                    "{elsewhere}, envelope {index}"
                );
                let body: serde_json::Value =
                    serde_json::from_slice(&body_bytes(response).await).unwrap();
                assert_eq!(body["errors"][0]["code"], "DENIED", "{body}");
                assert_eq!(
                    push_image(&app, elsewhere, authorization, *over_tls, &config).await,
                    StatusCode::FORBIDDEN,
                    "{elsewhere} manifest, envelope {index}"
                );
            }
        }
    }

    /// A manifest PUT, PATCH and completion are each checked on their own,
    /// not only the upload's first POST.
    #[tokio::test]
    async fn every_write_verb_is_held_to_the_scope() {
        let (state, _dir, tokens) = scoped_state().await;
        let app = test_router(state);
        let authorization = format!("Bearer {}", tokens.team_a_deployer);
        let config = b"{}".to_vec();
        let digest = compute_sha256(&config);
        for (method, uri) in [
            (
                "PATCH",
                "/v2/team-b/web/blobs/uploads/some-upload".to_string(),
            ),
            (
                "PUT",
                format!(
                    "/v2/team-b/web/blobs/uploads/some-upload?digest={}",
                    digest.as_str()
                ),
            ),
            ("PUT", "/v2/team-b/web/manifests/v1".to_string()),
        ] {
            let response = app
                .clone()
                .oneshot(with_body(
                    client_request(method, &uri, Some(&authorization), false),
                    manifest_body(&digest, config.len()),
                ))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::FORBIDDEN, "{method} {uri}");
        }
    }

    #[tokio::test]
    async fn unscoped_deployer_still_pushes_anywhere() {
        let (state, _dir, tokens) = scoped_state().await;
        let app = test_router(state);
        for (over_tls, authorization) in [
            (false, format!("Bearer {}", tokens.deployer)),
            (true, basic("ci", &tokens.deployer)),
        ] {
            for repository in ["team-b/web", "web", "library/redis"] {
                let config = format!("{{\"tls\":{over_tls}}}").into_bytes();
                assert_eq!(
                    push_image(&app, repository, &authorization, over_tls, &config).await,
                    StatusCode::CREATED,
                    "{repository} tls={over_tls}"
                );
            }
        }
    }

    /// Replication, the build runner and upgrade pushes present the service
    /// token. It is the system principal, which no user scope applies to.
    #[tokio::test]
    async fn the_service_token_still_writes_every_repository() {
        let (state, _dir, _tokens) = scoped_state().await;
        let app = test_router(state);
        let authorization = format!("Bearer {SERVICE_TOKEN}");
        let bytes = b"the new bun binary".to_vec();
        let digest = compute_sha256(&bytes);
        for repository in [crate::upgrade::BINARY_BLOB_REPO, "team-b/web", "web"] {
            let response = app
                .clone()
                .oneshot(with_body(
                    client_request(
                        "POST",
                        &format!("/v2/{repository}/blobs/uploads/?digest={}", digest.as_str()),
                        Some(&authorization),
                        false,
                    ),
                    bytes.clone(),
                ))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::CREATED, "{repository}");
        }
    }

    /// `relish build` uploads the caller's context before `/v1/build`
    /// checks the destination, so a scoped Deployer must still get it in.
    #[tokio::test]
    async fn scoped_deployer_may_upload_a_build_context() {
        let (state, _dir, tokens) = scoped_state().await;
        let app = test_router(state);
        let context = b"a tarred build context".to_vec();
        let url = format!(
            "/v2/{}/blobs/uploads/?digest={}",
            super::super::build::BUILD_CONTEXT_REPOSITORY,
            compute_sha256(&context).as_str()
        );
        let authorization = format!("Bearer {}", tokens.team_a_deployer);
        let response = app
            .oneshot(with_body(
                client_request("POST", &url, Some(&authorization), false),
                context,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);
    }

    /// Pulls are held to the same scope as `/v1/status`: a scoped reader
    /// sees its namespace's repositories and no one else's.
    #[tokio::test]
    async fn namespace_scoped_reader_pulls_only_its_namespace() {
        let (state, _dir, tokens) = scoped_state().await;
        let app = test_router(state);
        let push = format!("Bearer {}", tokens.deployer);
        let own = b"{\"own\":true}".to_vec();
        let other = b"{\"own\":false}".to_vec();
        assert_eq!(
            push_image(&app, "team-a/web", &push, false, &own).await,
            StatusCode::CREATED
        );
        assert_eq!(
            push_image(&app, "team-b/web", &push, false, &other).await,
            StatusCode::CREATED
        );

        for authorization in [
            format!("Bearer {}", tokens.team_a_reader),
            basic("team-a-puller", &tokens.team_a_reader),
        ] {
            let get = |uri: String| {
                let app = app.clone();
                let authorization = authorization.clone();
                async move {
                    app.oneshot(client_request("GET", &uri, Some(&authorization), true))
                        .await
                        .unwrap()
                        .status()
                }
            };
            let own_blob = compute_sha256(&own);
            let other_blob = compute_sha256(&other);
            assert_eq!(get("/v2/".into()).await, StatusCode::OK);
            assert_eq!(
                get("/v2/team-a/web/manifests/v1".into()).await,
                StatusCode::OK
            );
            assert_eq!(get("/v2/team-a/web/tags/list".into()).await, StatusCode::OK);
            assert_eq!(
                get(format!("/v2/team-a/web/blobs/{}", own_blob.as_str())).await,
                StatusCode::OK
            );
            for uri in [
                "/v2/team-b/web/manifests/v1".to_string(),
                "/v2/team-b/web/tags/list".to_string(),
                format!("/v2/team-b/web/blobs/{}", other_blob.as_str()),
                "/v2/web/tags/list".to_string(),
            ] {
                assert_eq!(get(uri.clone()).await, StatusCode::FORBIDDEN, "{uri}");
            }
            // Blobs are shared by digest, so naming an in-scope repository
            // must not unlock another namespace's layer.
            assert_eq!(
                get(format!("/v2/team-a/web/blobs/{}", other_blob.as_str())).await,
                StatusCode::NOT_FOUND
            );
        }
    }

    #[tokio::test]
    async fn scoped_publication_requires_authority_for_every_descriptor() {
        let (state, _dir, tokens) = scoped_state().await;
        let app = test_router(state);
        let ordinary = b"{}";
        let other_digest = compute_sha256(ordinary);
        assert_eq!(
            push_image(
                &app,
                "team-b/web",
                &format!("Bearer {}", tokens.deployer),
                false,
                ordinary
            )
            .await,
            StatusCode::CREATED
        );
        let response = app
            .clone()
            .oneshot(with_body(
                client_request(
                    "PUT",
                    "/v2/team-a/web/manifests/v1",
                    Some(&format!("Bearer {}", tokens.team_a_deployer)),
                    true,
                ),
                manifest_body(&other_digest, ordinary.len()),
            ))
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            StatusCode::FORBIDDEN,
            "physical presence is not descriptor authority"
        );
        let response = app
            .oneshot(client_request(
                "GET",
                &format!("/v2/team-a/web/blobs/{}", other_digest.as_str()),
                Some(&format!("Bearer {}", tokens.team_a_reader)),
                true,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn scoped_blob_probe_does_not_skip_a_required_repository_upload() {
        let (state, _dir, tokens) = scoped_state().await;
        let app = test_router(state);
        let ordinary = b"{}";
        let digest = compute_sha256(ordinary);
        assert_eq!(
            push_image(
                &app,
                "team-b/web",
                &format!("Bearer {}", tokens.deployer),
                false,
                ordinary
            )
            .await,
            StatusCode::CREATED
        );
        let response = app
            .oneshot(client_request(
                "HEAD",
                &format!("/v2/team-a/web/blobs/{}", digest.as_str()),
                Some(&format!("Bearer {}", tokens.team_a_deployer)),
                true,
            ))
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            StatusCode::NOT_FOUND,
            "a client must upload bytes it cannot reuse authoritatively"
        );
    }

    #[tokio::test]
    async fn scoped_layer_and_index_publication_need_destination_authority() {
        let (state, _dir, tokens) = scoped_state().await;
        let app = test_router(state);
        let other = b"{}";
        let other_config = compute_sha256(other);
        let foreign_manifest = manifest_body(&other_config, other.len());
        assert_eq!(
            push_image(
                &app,
                "team-b/web",
                &format!("Bearer {}", tokens.deployer),
                false,
                other
            )
            .await,
            StatusCode::CREATED
        );
        let own = b"own configuration";
        let own_config = compute_sha256(own);
        let authorization = format!("Bearer {}", tokens.team_a_deployer);
        assert_eq!(
            push_image(&app, "team-a/web", &authorization, true, own).await,
            StatusCode::CREATED
        );
        let layer_body = serde_json::to_vec(&serde_json::json!({
            "schemaVersion":2, "mediaType":"application/vnd.oci.image.manifest.v1+json",
            "config":{"digest":own_config.as_str(),"size":own.len()},
            "layers":[{"digest":other_config.as_str(),"size":other.len()}]
        }))
        .unwrap();
        let index_body = serde_json::to_vec(&serde_json::json!({
            "schemaVersion":2, "mediaType":"application/vnd.oci.image.index.v1+json",
            "manifests":[{"digest":compute_sha256(&foreign_manifest).as_str(),"size":foreign_manifest.len()}]
        })).unwrap();
        for body in [layer_body, index_body] {
            let response = app
                .clone()
                .oneshot(with_body(
                    client_request(
                        "PUT",
                        "/v2/team-a/web/manifests/foreign",
                        Some(&authorization),
                        true,
                    ),
                    body,
                ))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::FORBIDDEN);
        }
        // A normal push supplies the destination bytes and remains usable.
        assert_eq!(
            push_image(&app, "team-a/web", &authorization, true, other).await,
            StatusCode::CREATED
        );
        let own_index = serde_json::to_vec(&serde_json::json!({
            "schemaVersion":2, "mediaType":"application/vnd.oci.image.index.v1+json",
            "manifests":[{"digest":compute_sha256(&foreign_manifest).as_str(),"size":foreign_manifest.len()}]
        })).unwrap();
        let response = app
            .oneshot(with_body(
                client_request(
                    "PUT",
                    "/v2/team-a/web/manifests/index",
                    Some(&authorization),
                    true,
                ),
                own_index,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);
    }

    #[tokio::test]
    async fn unscoped_reader_still_pulls_everything() {
        let (state, _dir, tokens) = scoped_state().await;
        let app = test_router(state);
        let config = b"{\"bare\":true}".to_vec();
        assert_eq!(
            push_image(
                &app,
                "web",
                &format!("Bearer {}", tokens.deployer),
                false,
                &config
            )
            .await,
            StatusCode::CREATED
        );
        let authorization = format!("Bearer {}", tokens.reader);
        for uri in [
            "/v2/web/manifests/v1".to_string(),
            format!(
                "/v2/team-b/other/blobs/{}",
                compute_sha256(&config).as_str()
            ),
        ] {
            let response = app
                .clone()
                .oneshot(client_request("GET", &uri, Some(&authorization), false))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK, "{uri}");
        }
    }

    async fn body_bytes(response: Response) -> Vec<u8> {
        response
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec()
    }

    #[tokio::test]
    async fn v2_check_returns_200() {
        let (state, _dir) = test_state();
        let app = test_router(state);

        let response = app
            .oneshot(
                axum::http::Request::builder()
                    .uri("/v2/")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn blob_head_not_found() {
        let (state, _dir) = test_state();
        let app = test_router(state);

        let digest = "sha256:0000000000000000000000000000000000000000000000000000000000000000";
        let response = app
            .oneshot(
                axum::http::Request::builder()
                    .method("HEAD")
                    .uri(format!("/v2/myapp/blobs/{digest}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn blob_get_not_found() {
        let (state, _dir) = test_state();
        let app = test_router(state);

        let digest = "sha256:0000000000000000000000000000000000000000000000000000000000000000";
        let response = app
            .oneshot(
                axum::http::Request::builder()
                    .uri(format!("/v2/myapp/blobs/{digest}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    /// #892: a blob GET read the whole blob into memory before answering, so
    /// a node serving a 114 MB upgrade binary held it once per fetch. It now
    /// streams the file, in pieces no larger than the read buffer.
    #[tokio::test]
    async fn blob_get_streams_a_large_blob_in_bounded_pieces() {
        let (state, _dir) = test_state();
        let data: Vec<u8> = (0..3 * 1024 * 1024 + 17).map(|i| (i % 251) as u8).collect();
        let digest = compute_sha256(&data);
        state.store.write_blob(&data, &digest).unwrap();
        let app = test_router(state);

        let response = app
            .oneshot(
                axum::http::Request::builder()
                    .uri(format!("/v2/myapp/blobs/{}", digest.as_str()))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()["content-length"],
            data.len().to_string().as_str()
        );
        let mut frames = response.into_body().into_data_stream();
        let mut received = Vec::new();
        let mut largest = 0;
        while let Some(frame) = frames.next().await {
            let frame = frame.unwrap();
            largest = largest.max(frame.len());
            received.extend_from_slice(&frame);
        }
        assert_eq!(received, data);
        assert!(
            largest <= BLOB_READ_CHUNK_BYTES,
            "a {}-byte blob arrived in a {largest}-byte piece",
            data.len()
        );
    }

    /// Helper: push a single blob through the upload API.
    async fn push_blob(app: &Router, name: &str, data: &[u8]) -> Digest {
        let digest = compute_sha256(data);

        // Initiate upload
        let resp = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri(format!("/v2/{name}/blobs/uploads/"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::ACCEPTED);
        let location = resp.headers()["location"].to_str().unwrap().to_string();

        // Upload data via PATCH. The 202 must carry a Location for the
        // next request — containers/image (buildah 1.33+) reads it
        // strictly, and its absence broke real `buildah push` (12b.2).
        let resp = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .method("PATCH")
                    .uri(&location)
                    .body(Body::from(data.to_vec()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::ACCEPTED);
        let location = resp.headers()["location"].to_str().unwrap().to_string();

        // Complete upload; the 201 names the created blob's location.
        let resp = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .method("PUT")
                    .uri(format!("{location}?digest={}", digest.as_str()))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);
        assert!(resp.headers().contains_key("location"));

        digest
    }

    /// Helper: start an upload session and return its location.
    async fn open_upload_session(app: &Router, name: &str) -> String {
        let resp = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri(format!("/v2/{name}/blobs/uploads/"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::ACCEPTED);
        resp.headers()["location"].to_str().unwrap().to_string()
    }

    /// Helper: send one chunk with a `Content-Range` header.
    async fn patch_chunk(
        app: &Router,
        location: &str,
        content_range: &str,
        chunk: &[u8],
    ) -> Response {
        app.clone()
            .oneshot(
                axum::http::Request::builder()
                    .method("PATCH")
                    .uri(location)
                    .header("content-range", content_range)
                    .header("content-length", chunk.len())
                    .body(Body::from(chunk.to_vec()))
                    .unwrap(),
            )
            .await
            .unwrap()
    }

    /// #2539: chunks that say where they start, in order, make one blob.
    #[tokio::test]
    async fn in_order_content_range_chunks_complete_the_upload() {
        let (state, _dir) = test_state();
        let app = test_router(state);
        let location = open_upload_session(&app, "chunked").await;
        let first = patch_chunk(&app, &location, "0-4", b"hello").await;
        assert_eq!(first.status(), StatusCode::ACCEPTED);
        assert_eq!(first.headers()["range"], "0-4");
        let second = patch_chunk(&app, &location, "5-10", b" world").await;
        assert_eq!(second.status(), StatusCode::ACCEPTED);
        assert_eq!(second.headers()["range"], "0-10");

        let digest = compute_sha256(b"hello world");
        let done = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .method("PUT")
                    .uri(format!("{location}?digest={}", digest.as_str()))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(done.status(), StatusCode::CREATED);
    }

    /// #2539: a chunk that doesn't start where the upload ends is refused
    /// with 416, as the OCI distribution spec says, and the upload keeps its
    /// bytes. The 416 says how much the registry has, so the client can
    /// resume. A retried chunk whose first answer was lost is the common
    /// case: before, its bytes were appended twice and the push failed only
    /// at the final digest check.
    #[tokio::test]
    async fn an_out_of_order_patch_chunk_is_refused_with_416() {
        let (state, _dir) = test_state();
        let app = test_router(state);
        let location = open_upload_session(&app, "chunked").await;
        let first = patch_chunk(&app, &location, "0-4", b"hello").await;
        assert_eq!(first.status(), StatusCode::ACCEPTED);

        // The same chunk again (its 202 was lost), and one that skips ahead.
        for (range, chunk) in [("0-4", &b"hello"[..]), ("7-12", &b" world"[..])] {
            let refused = patch_chunk(&app, &location, range, chunk).await;
            assert_eq!(
                refused.status(),
                StatusCode::RANGE_NOT_SATISFIABLE,
                "chunk {range}"
            );
            assert_eq!(refused.headers()["range"], "0-4");
            assert!(refused.headers().contains_key("location"));
        }

        // The session survived: the right next chunk is accepted.
        let next = patch_chunk(&app, &location, "5-10", b" world").await;
        assert_eq!(next.status(), StatusCode::ACCEPTED);
        assert_eq!(next.headers()["range"], "0-10");
    }

    /// #2539: a `Content-Range` that isn't `<start>-<end>`, or whose length
    /// disagrees with the body's `Content-Length`, is a bad request.
    #[tokio::test]
    async fn a_malformed_content_range_is_refused() {
        let (state, _dir) = test_state();
        let app = test_router(state);
        let location = open_upload_session(&app, "chunked").await;
        for range in ["", "five-ten", "4-0", "0-", "-4"] {
            let refused = patch_chunk(&app, &location, range, b"hello").await;
            assert_eq!(refused.status(), StatusCode::BAD_REQUEST, "range {range:?}");
        }
        let short = patch_chunk(&app, &location, "0-9", b"hello").await;
        assert_eq!(short.status(), StatusCode::BAD_REQUEST);
        // `bytes 0-4/*` is the RFC 9110 spelling some clients send.
        let rfc = patch_chunk(&app, &location, "bytes 0-4/*", b"hello").await;
        assert_eq!(rfc.status(), StatusCode::ACCEPTED);
    }

    #[tokio::test]
    async fn a_docker_schema_2_manifest_is_served_as_its_own_media_type() {
        // docker 28 pushes Docker schema 2 manifests, and on pull refuses
        // one whose content type disagrees with its `mediaType` field.
        let (state, _dir) = test_state();
        let app = test_router(state);
        let config = b"docker config";
        let layer = b"docker layer";
        let config_digest = push_blob(&app, "myapp", config).await;
        let layer_digest = push_blob(&app, "myapp", layer).await;
        let docker_manifest = "application/vnd.docker.distribution.manifest.v2+json";
        let manifest = serde_json::json!({
            "schemaVersion": 2,
            "mediaType": docker_manifest,
            "config": {
                "digest": config_digest.as_str(),
                "size": config.len(),
                "mediaType": "application/vnd.docker.container.image.v1+json"
            },
            "layers": [{
                "digest": layer_digest.as_str(),
                "size": layer.len(),
                "mediaType": "application/vnd.docker.image.rootfs.diff.tar.gzip"
            }]
        });
        let put = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .method("PUT")
                    .uri("/v2/myapp/manifests/v1")
                    .header("content-type", docker_manifest)
                    .body(Body::from(serde_json::to_vec(&manifest).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(put.status(), StatusCode::CREATED);

        for method in ["GET", "HEAD"] {
            let response = app
                .clone()
                .oneshot(
                    axum::http::Request::builder()
                        .method(method)
                        .uri("/v2/myapp/manifests/v1")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK, "{method}");
            assert_eq!(
                response.headers()["content-type"],
                docker_manifest,
                "{method}"
            );
        }
    }

    /// A Docker schema 2 manifest with `bytes` as the value of a field
    /// Pickle doesn't know, so only that field is unusual.
    async fn docker_manifest_with_unknown_field(app: &Router, bytes: &[u8]) -> Vec<u8> {
        let config_digest = push_blob(app, "myapp", b"docker config").await;
        let mut body = br#"{"unknown": ""#.to_vec();
        body.extend_from_slice(bytes);
        body.extend_from_slice(
            format!(
                r#"", "schemaVersion": 2,
                "mediaType": "application/vnd.docker.distribution.manifest.v2+json",
                "config": {{"digest": "{}", "size": 13}}, "layers": []}}"#,
                config_digest.as_str()
            )
            .as_bytes(),
        );
        body
    }

    /// Found by the `oci_manifest_push` fuzz target (#1398). serde skips a
    /// field it doesn't know without checking its UTF-8, so the push parse
    /// accepted this body, and the serving side, which reads the whole
    /// document, couldn't parse it and served a Docker manifest as OCI.
    /// JSON is UTF-8 (RFC 8259), so the push is refused instead.
    #[tokio::test]
    async fn push_manifest_that_is_not_utf8_returns_400() {
        let (state, _dir) = test_state();
        let app = test_router(state);
        // Control: the same body with ordinary text is accepted.
        let fine = docker_manifest_with_unknown_field(&app, b"fine").await;
        let resp = put_manifest(&app, "/v2/myapp/manifests/fine", fine).await;
        assert_eq!(resp.status(), StatusCode::CREATED);

        let body = docker_manifest_with_unknown_field(&app, b"\xff\xff").await;
        let resp = put_manifest(&app, "/v2/myapp/manifests/latest", body).await;
        assert_oci_error(resp, "MANIFEST_INVALID").await;
    }

    /// The same disagreement through an escape: a lone UTF-16 surrogate is
    /// valid UTF-8 text but not a valid JSON string.
    #[tokio::test]
    async fn push_manifest_with_a_lone_surrogate_returns_400() {
        let (state, _dir) = test_state();
        let app = test_router(state);
        let body = docker_manifest_with_unknown_field(&app, br"\udc00").await;
        let resp = put_manifest(&app, "/v2/myapp/manifests/latest", body).await;
        assert_oci_error(resp, "MANIFEST_INVALID").await;
    }

    #[tokio::test]
    async fn full_push_pull_round_trip() {
        let (state, _dir) = test_state();
        let app = test_router(state);

        // Push config blob
        let config_data = b"config blob data";
        let config_digest = push_blob(&app, "myapp", config_data).await;

        // Push layer blob
        let layer_data = b"layer blob data here";
        let layer_digest = push_blob(&app, "myapp", layer_data).await;

        // Push manifest
        let manifest_json = serde_json::json!({
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.manifest.v1+json",
            "config": {
                "digest": config_digest.as_str(),
                "size": config_data.len(),
                "mediaType": "application/vnd.oci.image.config.v1+json"
            },
            "layers": [{
                "digest": layer_digest.as_str(),
                "size": layer_data.len(),
                "mediaType": "application/vnd.oci.image.layer.v1.tar+gzip"
            }]
        });

        let resp = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .method("PUT")
                    .uri("/v2/myapp/manifests/latest")
                    .body(Body::from(serde_json::to_vec(&manifest_json).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);

        // Pull manifest back by tag
        let resp = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .uri("/v2/myapp/manifests/latest")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let manifest_digest = resp.headers()["docker-content-digest"].clone();
        let manifest_body = body_bytes(resp).await;
        assert!(!manifest_body.is_empty());

        // `crane` and containerd HEAD a manifest before pushing or pulling
        // it; a 405 here aborts the whole push.
        let resp = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .method("HEAD")
                    .uri("/v2/myapp/manifests/latest")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.headers()["docker-content-digest"], manifest_digest);
        assert_eq!(
            resp.headers()["content-length"],
            manifest_body.len().to_string().as_str()
        );
        assert!(body_bytes(resp).await.is_empty());
        let resp = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .method("HEAD")
                    .uri("/v2/myapp/manifests/missing")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);

        // Pull layer blob back
        let resp = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .uri(format!("/v2/myapp/blobs/{}", layer_digest.as_str()))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let blob_body = body_bytes(resp).await;
        assert_eq!(blob_body, layer_data);
    }

    /// Push a manifest body and return the response.
    async fn put_manifest(app: &Router, uri: &str, body: Vec<u8>) -> Response {
        app.clone()
            .oneshot(
                axum::http::Request::builder()
                    .method("PUT")
                    .uri(uri)
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap()
    }

    /// Assert an OCI error body carries the expected error code.
    async fn assert_oci_error(resp: Response, code: &str) {
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let body = body_bytes(resp).await;
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["errors"][0]["code"], code, "body: {json}");
    }

    #[test]
    fn cache_namespace_is_reserved() {
        assert!(is_reserved_cache_repo("cache"));
        assert!(is_reserved_cache_repo("cache/docker.io/library/redis"));
        // Not the reserved namespace.
        assert!(!is_reserved_cache_repo("cached"));
        assert!(!is_reserved_cache_repo("myteam/cache-warmer"));
        assert!(!is_reserved_cache_repo("redis"));
    }

    /// M3: a client push to the reserved `cache/` namespace is refused, so it
    /// can't poison the pull-through cache to bypass signature checks.
    #[tokio::test]
    async fn push_to_cache_namespace_is_forbidden() {
        let (state, _dir) = test_state();
        let app = test_router(state);
        let manifest_json = serde_json::json!({
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.manifest.v1+json",
            "config": { "digest": format!("sha256:{}", "b".repeat(64)), "size": 1 },
            "layers": []
        });
        let resp = put_manifest(
            &app,
            "/v2/cache/docker.io/library/redis/manifests/7",
            serde_json::to_vec(&manifest_json).unwrap(),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    }

    /// REG3: a manifest referencing a blob the registry never received
    /// is rejected with `MANIFEST_BLOB_UNKNOWN` — the previous version
    /// of this test asserted Created, encoding the bug.
    #[tokio::test]
    async fn push_manifest_with_missing_layer_returns_400() {
        let (state, _dir) = test_state();
        let app = test_router(state);

        // Push config blob only (no layer)
        let config_data = b"config";
        let config_digest = push_blob(&app, "myapp", config_data).await;

        let missing_digest = format!("sha256:{}", "a".repeat(64));
        let manifest_json = serde_json::json!({
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.manifest.v1+json",
            "config": {
                "digest": config_digest.as_str(),
                "size": config_data.len()
            },
            "layers": [{
                "digest": missing_digest,
                "size": 100
            }]
        });

        let resp = put_manifest(
            &app,
            "/v2/myapp/manifests/latest",
            serde_json::to_vec(&manifest_json).unwrap(),
        )
        .await;
        assert_oci_error(resp, "MANIFEST_BLOB_UNKNOWN").await;
    }

    /// #2413: a tag follows the OCI grammar, so it can never hold a `:` and
    /// make its catalogue key ambiguous with another repository's.
    #[tokio::test]
    async fn a_tag_with_a_colon_is_refused_with_tag_invalid() {
        let (state, _dir) = test_state();
        let app = test_router(state);
        let config = push_blob(&app, "web", b"config").await;
        for tag in ["x:y", ".hidden", "-dash", &"t".repeat(129)] {
            let resp = put_manifest(
                &app,
                &format!("/v2/web/manifests/{tag}"),
                manifest_body(&config, 6),
            )
            .await;
            assert_oci_error(resp, "TAG_INVALID").await;
        }
        // The longest valid tag and a digest reference still pass.
        let resp = put_manifest(
            &app,
            &format!("/v2/web/manifests/{}", "t".repeat(128)),
            manifest_body(&config, 6),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::CREATED);
    }

    /// #2413: a repository name follows the OCI grammar.
    #[tokio::test]
    async fn a_repository_name_outside_the_oci_grammar_is_refused_with_name_invalid() {
        let (state, _dir) = test_state();
        let app = test_router(state);
        for name in [
            "Web%20App",
            "web:x",
            "Web",
            "team//web",
            "web/",
            "-web",
            "web..x",
        ] {
            let resp = app
                .clone()
                .oneshot(
                    axum::http::Request::builder()
                        .method("POST")
                        .uri(format!("/v2/{name}/blobs/uploads/"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_oci_error(resp, "NAME_INVALID").await;
        }
        // The internal names relish and the cluster use still pass.
        for name in [
            "_buildcontext",
            "reliaburger-bun",
            "cache/docker.io/library/redis",
            "team-a/web.api__x/v-1",
        ] {
            let resp = app
                .clone()
                .oneshot(
                    axum::http::Request::builder()
                        .method("POST")
                        .uri(format!("/v2/{name}/blobs/uploads/"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::ACCEPTED, "{name}");
        }
    }

    /// #2431: a push refused for the file count tells the client which
    /// limit it hit and the setting that raises it.
    #[tokio::test]
    async fn a_push_refused_for_the_file_count_names_the_limit() {
        let (state, _dir) = test_state();
        state.store.configure_file_limit(0).unwrap();
        let app = test_router(state);
        let response = app
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri("/v2/web/blobs/uploads/")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
        let body: serde_json::Value = serde_json::from_slice(&body_bytes(response).await).unwrap();
        let message = body["errors"][0]["message"].as_str().unwrap();
        assert!(message.contains("0 files"), "{message}");
        assert!(message.contains("[images] max_files"), "{message}");
    }

    #[tokio::test]
    async fn push_manifest_with_invalid_json_returns_400() {
        let (state, _dir) = test_state();
        let app = test_router(state);

        let resp = put_manifest(
            &app,
            "/v2/myapp/manifests/latest",
            b"not json at all {{{".to_vec(),
        )
        .await;
        assert_oci_error(resp, "MANIFEST_INVALID").await;
    }

    #[tokio::test]
    async fn push_manifest_without_media_type_returns_400() {
        let (state, _dir) = test_state();
        let app = test_router(state);

        let config_data = b"config";
        let config_digest = push_blob(&app, "myapp", config_data).await;
        let manifest_json = serde_json::json!({
            "schemaVersion": 2,
            "config": { "digest": config_digest.as_str(), "size": config_data.len() },
            "layers": []
        });

        // No embedded mediaType and no Content-Type header.
        let resp = put_manifest(
            &app,
            "/v2/myapp/manifests/latest",
            serde_json::to_vec(&manifest_json).unwrap(),
        )
        .await;
        assert_oci_error(resp, "MANIFEST_INVALID").await;
    }

    #[tokio::test]
    async fn push_manifest_with_unknown_media_type_returns_400() {
        let (state, _dir) = test_state();
        let app = test_router(state);

        let manifest_json = serde_json::json!({
            "schemaVersion": 2,
            "mediaType": "application/vnd.example.made-up.v1+json",
            "config": { "digest": "sha256:0", "size": 1 },
        });

        let resp = put_manifest(
            &app,
            "/v2/myapp/manifests/latest",
            serde_json::to_vec(&manifest_json).unwrap(),
        )
        .await;
        assert_oci_error(resp, "MANIFEST_INVALID").await;
    }

    #[tokio::test]
    async fn push_manifest_with_content_type_header_media_type_is_accepted() {
        let (state, _dir) = test_state();
        let app = test_router(state);

        let config_data = b"config";
        let config_digest = push_blob(&app, "myapp", config_data).await;
        // Embedded mediaType omitted; carried in the header instead.
        let manifest_json = serde_json::json!({
            "schemaVersion": 2,
            "config": { "digest": config_digest.as_str(), "size": config_data.len() },
            "layers": []
        });

        let resp = app
            .oneshot(
                axum::http::Request::builder()
                    .method("PUT")
                    .uri("/v2/myapp/manifests/latest")
                    .header("content-type", "application/vnd.oci.image.manifest.v1+json")
                    .body(Body::from(serde_json::to_vec(&manifest_json).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);
    }

    #[tokio::test]
    async fn push_manifest_with_size_mismatch_returns_400() {
        let (state, _dir) = test_state();
        let app = test_router(state);

        let config_data = b"config";
        let config_digest = push_blob(&app, "myapp", config_data).await;
        let manifest_json = serde_json::json!({
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.manifest.v1+json",
            "config": {
                "digest": config_digest.as_str(),
                "size": config_data.len() + 5, // lies about the size
            },
            "layers": []
        });

        let resp = put_manifest(
            &app,
            "/v2/myapp/manifests/latest",
            serde_json::to_vec(&manifest_json).unwrap(),
        )
        .await;
        assert_oci_error(resp, "MANIFEST_INVALID").await;
    }

    #[tokio::test]
    async fn push_manifest_with_malformed_descriptor_digest_returns_400() {
        let (state, _dir) = test_state();
        let app = test_router(state);

        let config_data = b"config";
        let config_digest = push_blob(&app, "myapp", config_data).await;
        let manifest_json = serde_json::json!({
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.manifest.v1+json",
            "config": { "digest": config_digest.as_str(), "size": config_data.len() },
            "layers": [{ "digest": "md5:definitely-not-a-digest", "size": 4 }]
        });

        let resp = put_manifest(
            &app,
            "/v2/myapp/manifests/latest",
            serde_json::to_vec(&manifest_json).unwrap(),
        )
        .await;
        assert_oci_error(resp, "MANIFEST_INVALID").await;
    }

    /// REG3: a rejected manifest leaves no trace — no blob, no tag.
    #[tokio::test]
    async fn rejected_manifest_is_not_stored_or_tagged() {
        let (state, _dir) = test_state();
        let store = Arc::clone(&state.store);
        let catalog = Arc::clone(&state.catalog);
        let app = test_router(state);

        let body = serde_json::to_vec(&serde_json::json!({
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.manifest.v1+json",
            "config": {
                "digest": format!("sha256:{}", "b".repeat(64)),
                "size": 4
            },
            "layers": []
        }))
        .unwrap();
        let manifest_digest = compute_sha256(&body);

        let resp = put_manifest(&app, "/v2/myapp/manifests/latest", body).await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        assert!(!store.has_blob(&manifest_digest));
        assert!(
            catalog
                .read()
                .await
                .get_manifest_by_tag("myapp", "latest")
                .is_none()
        );
    }

    /// The manifest GET must return the exact bytes that were pushed:
    /// content addressing sees the client's bytes, not a re-serialise.
    #[tokio::test]
    async fn manifest_get_returns_byte_identical_body() {
        let (state, _dir) = test_state();
        let app = test_router(state);

        let config_data = b"config bytes";
        let config_digest = push_blob(&app, "myapp", config_data).await;
        // Deliberately quirky formatting: whitespace and key order
        // must survive the round trip.
        let body = format!(
            "{{\"schemaVersion\": 2,\n  \"layers\": [],\n  \"config\": {{\"size\": {}, \"digest\": \"{}\"}},\n  \"mediaType\": \"application/vnd.oci.image.manifest.v1+json\"}}",
            config_data.len(),
            config_digest.as_str()
        )
        .into_bytes();

        let resp = put_manifest(&app, "/v2/myapp/manifests/latest", body.clone()).await;
        assert_eq!(resp.status(), StatusCode::CREATED);

        let resp = app
            .oneshot(
                axum::http::Request::builder()
                    .uri("/v2/myapp/manifests/latest")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(body_bytes(resp).await, body);
    }

    /// Multi-arch push order: sub-manifests by digest, then the index.
    #[tokio::test]
    async fn push_image_index_after_sub_manifests_succeeds() {
        let (state, _dir) = test_state();
        let catalog = Arc::clone(&state.catalog);
        let app = test_router(state);

        let config_data = b"config";
        let config_digest = push_blob(&app, "myapp", config_data).await;
        let sub_manifest = serde_json::to_vec(&serde_json::json!({
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.manifest.v1+json",
            "config": { "digest": config_digest.as_str(), "size": config_data.len() },
            "layers": []
        }))
        .unwrap();
        let sub_digest = compute_sha256(&sub_manifest);

        // Sub-manifest pushed by digest reference, like docker does.
        let resp = put_manifest(
            &app,
            &format!("/v2/myapp/manifests/{}", sub_digest.as_str()),
            sub_manifest.clone(),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::CREATED);

        let index = serde_json::to_vec(&serde_json::json!({
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.index.v1+json",
            "manifests": [{
                "digest": sub_digest.as_str(),
                "size": sub_manifest.len(),
                "platform": { "architecture": "arm64", "os": "linux" }
            }]
        }))
        .unwrap();
        let resp = put_manifest(&app, "/v2/myapp/manifests/latest", index).await;
        assert_eq!(resp.status(), StatusCode::CREATED);

        // The catalogue remembers which platform each entry is for, so an
        // image listing can show it without reading the index blob.
        let catalog = catalog.read().await;
        let index = catalog.get_manifest_by_tag("myapp", "latest").unwrap();
        assert!(index.is_index());
        assert_eq!(index.layers[0].platform.as_deref(), Some("linux/arm64"));
    }

    /// REG3: an index whose sub-manifest was never pushed is refused.
    #[tokio::test]
    async fn push_image_index_with_missing_sub_manifest_returns_400() {
        let (state, _dir) = test_state();
        let app = test_router(state);

        let index = serde_json::to_vec(&serde_json::json!({
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.index.v1+json",
            "manifests": [{
                "digest": format!("sha256:{}", "c".repeat(64)),
                "size": 100
            }]
        }))
        .unwrap();
        let resp = put_manifest(&app, "/v2/myapp/manifests/latest", index).await;
        assert_oci_error(resp, "MANIFEST_BLOB_UNKNOWN").await;
    }

    /// A digest reference must name the bytes it carries.
    #[tokio::test]
    async fn push_manifest_by_mismatched_digest_reference_returns_400() {
        let (state, _dir) = test_state();
        let app = test_router(state);

        let config_data = b"config";
        let config_digest = push_blob(&app, "myapp", config_data).await;
        let body = serde_json::to_vec(&serde_json::json!({
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.manifest.v1+json",
            "config": { "digest": config_digest.as_str(), "size": config_data.len() },
            "layers": []
        }))
        .unwrap();

        let wrong = format!("sha256:{}", "d".repeat(64));
        let resp = put_manifest(&app, &format!("/v2/myapp/manifests/{wrong}"), body).await;
        assert_oci_error(resp, "DIGEST_INVALID").await;
    }

    #[tokio::test]
    async fn tags_list_empty() {
        let (state, _dir) = test_state();
        let app = test_router(state);

        let resp = app
            .oneshot(
                axum::http::Request::builder()
                    .uri("/v2/myapp/tags/list")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_bytes(resp).await;
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["tags"], serde_json::json!([]));
    }

    #[tokio::test]
    async fn manifest_get_not_found() {
        let (state, _dir) = test_state();
        let app = test_router(state);

        let resp = app
            .oneshot(
                axum::http::Request::builder()
                    .uri("/v2/myapp/manifests/nonexistent")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn blob_head_returns_size() {
        let (state, _dir) = test_state();
        let app = test_router(state);

        let data = b"some blob";
        let digest = push_blob(&app, "myapp", data).await;

        let resp = app
            .oneshot(
                axum::http::Request::builder()
                    .method("HEAD")
                    .uri(format!("/v2/myapp/blobs/{}", digest.as_str()))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()["content-length"].to_str().unwrap(),
            data.len().to_string()
        );
    }

    /// REG7/D11: a single-node push commits authoritatively and advertises
    /// that replication is still pending — never a durable-redundancy
    /// success it hasn't reached.
    #[tokio::test]
    async fn push_advertises_replication_pending() {
        let (state, _dir) = test_state();
        let app = test_router(state);

        let config_data = b"config";
        let config_digest = push_blob(&app, "myapp", config_data).await;
        let manifest_json = serde_json::json!({
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.manifest.v1+json",
            "config": { "digest": config_digest.as_str(), "size": config_data.len() },
            "layers": []
        });
        let resp = put_manifest(
            &app,
            "/v2/myapp/manifests/latest",
            serde_json::to_vec(&manifest_json).unwrap(),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::CREATED);
        assert_eq!(
            resp.headers().get("oci-replication").unwrap(),
            "pending",
            "push must honestly report replication is pending"
        );
    }

    #[tokio::test]
    async fn unavailable_catalogue_authority_refuses_reads() {
        let (mut state, _dir) = test_state();
        let (_tx, rx) =
            tokio::sync::watch::channel(crate::mustard::directory::NodeDirectory::default());
        state.forwarder = Some(
            super::super::authority::RegistryForwarder::new(
                crate::cluster::ClusterHttp::plaintext(),
                rx,
            )
            .against_plaintext_stand_in(),
        );
        let app = test_router(state.clone());
        for path in ["/v2/ordinary/manifests/latest", "/v2/ordinary/tags/list"] {
            assert_eq!(
                app.clone()
                    .oneshot(axum::http::Request::get(path).body(Body::empty()).unwrap())
                    .await
                    .unwrap()
                    .status(),
                StatusCode::SERVICE_UNAVAILABLE
            );
        }
        assert!(state.catalog_snapshot("ordinary").await.is_err());
    }

    #[tokio::test]
    async fn physical_quota_counts_bare_blobs_without_a_manifest() {
        let (mut state, _dir) = test_state();
        state.quota.total_bytes = 2 + serde_json::to_vec(&("web", Option::<&str>::None))
            .unwrap()
            .len() as u64;
        let app = test_router(state.clone());
        for (bytes, expected) in [
            (b"aa".as_slice(), StatusCode::CREATED),
            (b"bb".as_slice(), StatusCode::PAYLOAD_TOO_LARGE),
        ] {
            let digest = compute_sha256(bytes);
            let response = app
                .clone()
                .oneshot(
                    axum::http::Request::builder()
                        .method("POST")
                        .uri(format!("/v2/web/blobs/uploads/?digest={}", digest.as_str()))
                        .body(Body::from(bytes.to_vec()))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                expected,
                "bare blobs consume the physical ceiling"
            );
        }
        assert_eq!(state.store.list_blobs().unwrap().len(), 1);
        assert!(state.catalog.read().await.manifests.is_empty());
    }

    #[tokio::test]
    async fn physical_quota_refuses_an_oversized_chunk_before_disk_growth() {
        let (mut state, _dir) = test_state();
        state.quota.total_bytes = 2;
        let app = test_router(state.clone());
        let started = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri("/v2/web/blobs/uploads/")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(started.status(), StatusCode::ACCEPTED);
        let location = started.headers()["location"].to_str().unwrap();
        let response = app
            .oneshot(
                axum::http::Request::builder()
                    .method("PATCH")
                    .uri(location)
                    .body(Body::from(b"oversized".to_vec()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
        let paths = std::fs::read_dir(state.store.base_dir().join("uploads")).unwrap();
        assert_eq!(
            paths
                .map(|entry| entry.unwrap().metadata().unwrap().len())
                .sum::<u64>(),
            0
        );
    }

    #[tokio::test]
    async fn physical_quota_counts_distinct_repository_receipts_for_one_shared_blob() {
        let (mut state, _dir) = test_state();
        let receipt_bytes = serde_json::to_vec(&("repo-0", Option::<&str>::None))
            .unwrap()
            .len() as u64;
        // The third upload copy still fits; its new receipt must be refused
        // after digest verification rather than growing metadata past the cap.
        state.quota.total_bytes = 4 + 2 * receipt_bytes;
        let app = test_router(state.clone());
        let digest = compute_sha256(b"aa");
        for index in 0..10 {
            let response = app
                .clone()
                .oneshot(
                    axum::http::Request::builder()
                        .method("POST")
                        .uri(format!(
                            "/v2/repo-{index}/blobs/uploads/?digest={}",
                            digest.as_str()
                        ))
                        .body(Body::from(b"aa".to_vec()))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                if index < 2 {
                    StatusCode::CREATED
                } else {
                    StatusCode::PAYLOAD_TOO_LARGE
                }
            );
        }
        assert_eq!(state.store.list_blobs().unwrap().len(), 1);
        let receipts = state
            .store
            .blob_path(&digest)
            .parent()
            .unwrap()
            .join("repositories");
        assert_eq!(std::fs::read_dir(receipts).unwrap().count(), 2);
        assert_eq!(
            std::fs::read_dir(state.store.base_dir().join("uploads"))
                .unwrap()
                .count(),
            0
        );
    }

    /// REG8: a chunk against an expired upload session is refused, and the
    /// stale temp is swept.
    #[tokio::test]
    async fn expired_upload_session_chunk_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(BlobStore::new(dir.path()));
        let state = PickleState {
            store: Arc::clone(&store),
            catalog: Arc::new(RwLock::new(ManifestCatalog::default())),
            node_raft_id: 7,
            council: None,
            forwarder: None,
            test_leases: Default::default(),
            repository_writers: Default::default(),
            persist_path: None,
            auth: None,
            require_read_auth: false,
            allow_unauthenticated_bootstrap: true,
            quota: QuotaConfig::default(),
            // A zero TTL: any session is immediately expired on the next
            // chunk, which is exactly what we want to assert.
            sessions: UploadSessions::new(std::time::Duration::ZERO),
        };
        let app = test_router(state.clone());

        // Initiate a chunked upload.
        let resp = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri("/v2/web/blobs/uploads/")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::ACCEPTED);
        let location = resp.headers()["location"].to_str().unwrap().to_string();

        // The very next chunk is past the zero TTL: refused, not written.
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        let resp = app
            .oneshot(
                axum::http::Request::builder()
                    .method("PATCH")
                    .uri(&location)
                    .body(Body::from(b"data".to_vec()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    /// REG4: hashing a large blob runs off the async runtime, so it doesn't
    /// stall other requests. The runtime has one thread, and the upload's
    /// hash is held until the test releases it, as a long hash would run.
    /// A hash on the async thread would block that thread, the cheap
    /// request could only run after it, and the hold would time out instead
    /// of being released (#2955: two workers let the second answer anyway).
    #[tokio::test(flavor = "current_thread")]
    async fn large_blob_hash_does_not_block_other_requests() {
        let (state, _dir) = test_state();
        let hold = state.store.hold_upload_hashes();
        let app = test_router(state);

        let big = vec![0xABu8; 1024 * 1024];
        let digest = compute_sha256(&big);
        let push_app = app.clone();
        let push = tokio::spawn(async move {
            push_app
                .oneshot(
                    axum::http::Request::builder()
                        .method("POST")
                        .uri(format!("/v2/web/blobs/uploads/?digest={}", digest.as_str()))
                        .body(Body::from(big))
                        .unwrap(),
                )
                .await
                .unwrap()
                .status()
        });

        tokio::time::timeout(PICKLE_HANG_GUARD, hold.started())
            .await
            .expect("the upload reached its hash");
        assert!(
            !hold.passed(),
            "the hash held the only async thread until it gave up waiting"
        );
        let cheap = app
            .oneshot(
                axum::http::Request::builder()
                    .uri("/v2/")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(cheap.status(), StatusCode::OK);
        assert!(!hold.passed(), "the cheap request answered mid-hash");
        hold.release();
        assert_eq!(push.await.unwrap(), StatusCode::CREATED);
        assert!(hold.released_in_time());
    }
}
