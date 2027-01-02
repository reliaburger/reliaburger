//! API authentication middleware.
//!
//! Validates Bearer tokens from the `Authorization` header against
//! stored API tokens. Each request is checked for role and scope.

use std::sync::Arc;

use axum::extract::Request;
use axum::http::StatusCode;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use tokio::sync::RwLock;

use super::token;
use super::types::{ApiRole, ApiToken, TokenKind, TokenScope};

/// Shared token store, readable by the auth middleware.
///
/// Wrapped in `Arc<RwLock>` so it can be updated via Raft without
/// blocking request handling.
pub type TokenStore = Arc<RwLock<Vec<ApiToken>>>;

/// How often a long-lived stream (a followed log, the event stream, their
/// WebSocket twins, a deploy's progress) re-checks the credential that
/// opened it, so a revoked or expired token ends it (#2399). It matches the
/// SSE keep-alive period. Tests use a short one so they don't wait.
pub const CREDENTIAL_RECHECK_INTERVAL: std::time::Duration = if cfg!(test) {
    std::time::Duration::from_millis(200)
} else {
    std::time::Duration::from_secs(15)
};

/// Create an empty token store.
pub fn new_token_store() -> TokenStore {
    Arc::new(RwLock::new(Vec::new()))
}

/// When each API token last authenticated a request on this node, as Unix
/// seconds keyed by the token's principal id (`token:<digest>`).
///
/// Node-local and in memory on purpose (F05 I2): writing "last used" through
/// Raft would turn every authenticated request into a cluster-wide log entry.
/// `GET /v1/token/list` asks every node for its map and keeps the latest per
/// token. A restarted node forgets its share, which only ever makes a token
/// look *less* recently used than it was.
pub type TokenLastUsed = Arc<RwLock<std::collections::HashMap<String, u64>>>;

/// Create an empty last-used map.
pub fn new_token_last_used() -> TokenLastUsed {
    Arc::new(RwLock::new(std::collections::HashMap::new()))
}

/// Record that `principal_id` authenticated a request just now.
async fn record_token_use(last_used: &TokenLastUsed, principal_id: &str) {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    // The write lock covers one map insert; it's never held across I/O.
    let mut map = last_used.write().await;
    match map.get_mut(principal_id) {
        Some(seen) => *seen = (*seen).max(now),
        None => {
            map.insert(principal_id.to_string(), now);
        }
    }
}

/// Reserved name for the internal service principal (the derived service
/// token). Not a real user token; never stored in `SecurityState`.
pub const SYSTEM_PRINCIPAL: &str = "__system";

/// Reserved name for the appliance console's read-only principal (#2150),
/// the one [`super::token::derive_console_token`]'s token authenticates as.
/// Never a stored token.
pub const CONSOLE_PRINCIPAL: &str = "__console";

/// Whether `name` belongs to one of the built-in principals, which no user
/// token may take.
pub fn is_reserved_name(name: &str) -> bool {
    name == SYSTEM_PRINCIPAL || name == CONSOLE_PRINCIPAL
}

/// Verifies workload-identity JWTs presented as bearer tokens (PKI10).
///
/// The cluster mints these for its workloads (SPIFFE-style, signed with the
/// OIDC key); this is the consumer that lets a workload authenticate to the API
/// as itself. Verification is the constrained path — algorithm, key id, issuer,
/// audience, and `iat` are all checked — so a token minted for another cluster
/// or purpose is refused. The audience is the API's own
/// ([`super::oidc::api_audience`]): the `spiffe://<cluster>` token a workload
/// hands to cloud federation or its peers is not an API login.
///
/// The keys it accepts follow the council: [`refresh`](Self::refresh) takes
/// the active signing key and every retiring one still inside its window,
/// so a token signed before a rotation keeps working on every node (#709).
#[derive(Clone)]
pub struct WorkloadJwtVerifier {
    // A `watch` so `verify`, which runs synchronously inside the auth
    // middleware, reads the keys without a lock a refresh could hold.
    keys: Arc<tokio::sync::watch::Sender<Vec<super::oidc::OidcVerifyingKey>>>,
    constraints: super::oidc::JwtConstraints,
}

impl WorkloadJwtVerifier {
    /// Build a verifier from the cluster's OIDC config and trust-domain name,
    /// accepting that config's key until the first refresh.
    pub fn new(config: super::types::OidcSigningConfig, cluster_name: &str) -> Self {
        let constraints = super::oidc::JwtConstraints::for_api(&config, cluster_name);
        let keys = vec![super::oidc::OidcVerifyingKey::from(&config)];
        Self {
            keys: Arc::new(tokio::sync::watch::Sender::new(keys)),
            constraints,
        }
    }

    /// Accept the keys `state` signs and is retiring at `now` (Unix
    /// seconds). A state with no signing key leaves the keys as they were,
    /// as a replica that hasn't caught up would.
    pub fn refresh(&self, state: &super::types::SecurityState, now: u64) {
        if state.oidc_signing_config.is_none() {
            return;
        }
        let keys = super::oidc::verifying_keys(state, now);
        self.keys.send_if_modified(|current| {
            let changed = *current != keys;
            if changed {
                *current = keys;
            }
            changed
        });
    }

    /// Return the verified claims if `token` is a valid workload JWT for this
    /// cluster, else `None`.
    pub fn verify(&self, token: &str) -> Option<super::types::WorkloadJwtClaims> {
        super::oidc::verify_jwt_with_keys(token, &self.keys.borrow(), &self.constraints).ok()
    }
}

/// State shared with the auth middleware: the live user-token store plus the
/// optional side-channel service token (see [`super::token::derive_service_token`]).
#[derive(Clone)]
pub struct AuthState {
    /// User tokens, refreshed from Raft. Emptiness gates the bootstrap window.
    pub tokens: TokenStore,
    /// The cluster's internal service token, accepted as the system principal.
    /// `None` in single-node mode (no master key).
    pub service_token: Option<String>,
    /// The appliance console's token, derived from the service token and
    /// accepted as the read-only [`CONSOLE_PRINCIPAL`].
    pub console_token: Option<String>,
    /// Browser sessions, exchanged for a token at `POST /ui/session`. A valid
    /// session cookie authenticates a request as a read-only principal.
    pub sessions: super::session::SessionStore,
    /// Verifier for workload-identity JWT bearers. `None` disables JWT auth
    /// (single-node / pre-OIDC), leaving the token and session paths unchanged.
    pub jwt_verifier: Option<Arc<WorkloadJwtVerifier>>,
    /// When each user token last authenticated a request here.
    pub last_used: TokenLastUsed,
    /// This node's council seat, asked whether the node is out of touch
    /// when a token isn't in its list (#2822). `None` refuses an unknown
    /// token with a 401, as a node with no council does.
    pub council: Option<Arc<crate::council::CouncilNode>>,
    /// Whether the cluster runs without node certificates. There a node
    /// without a council seat never gets the leader's view, so it never
    /// learns the cluster's tokens (#3490).
    pub plaintext_cluster: bool,
}

impl AuthState {
    /// Build auth state from a token store and optional service token.
    pub fn new(tokens: TokenStore, service_token: Option<String>) -> Self {
        // A derivation can't fail for a token we hold; if it ever did, the
        // console would only lose its reads, so it's dropped, not fatal.
        let console_token = service_token
            .as_deref()
            .and_then(|service| super::token::derive_console_token(service).ok());
        Self {
            tokens,
            service_token,
            console_token,
            sessions: super::session::SessionStore::new(),
            jwt_verifier: None,
            last_used: new_token_last_used(),
            council: None,
            plaintext_cluster: false,
        }
    }

    /// Ask `council` whether this node is out of touch before refusing a
    /// token it doesn't hold, so a node cut off from the council says so
    /// with a 503 instead of calling a token it can't check invalid.
    pub fn with_council(mut self, council: Arc<crate::council::CouncilNode>) -> Self {
        self.council = Some(council);
        self
    }

    /// Say whether the cluster runs without node certificates.
    pub fn on_plaintext_cluster(mut self, plaintext: bool) -> Self {
        self.plaintext_cluster = plaintext;
        self
    }

    /// Share `last_used` with the API, so the token listing can read it.
    pub fn with_last_used(mut self, last_used: TokenLastUsed) -> Self {
        self.last_used = last_used;
        self
    }

    /// Attach a workload-JWT verifier, enabling JWT bearer authentication.
    pub fn with_jwt_verifier(mut self, verifier: WorkloadJwtVerifier) -> Self {
        self.jwt_verifier = Some(Arc::new(verifier));
        self
    }
}

/// The result of authenticating a request.
#[derive(Debug, Clone)]
pub struct AuthContext {
    /// The name of the authenticated token.
    pub token_name: String,
    /// Stable identifier for this exact credential, independent of its
    /// human-readable name.
    pub principal_id: String,
    /// The role every route checks. For an agent token it's always
    /// `ReadOnly`, whatever it was granted, so an agent can't change the
    /// cluster directly through any route, old or new (#1682).
    pub role: ApiRole,
    /// A person's token or an agent's.
    pub kind: TokenKind,
    /// The role the token was granted. Only the proposal and lease routes
    /// read it ([`authorize_proposer`]): an agent token granted `Deployer`
    /// may propose and take leases there.
    pub granted_role: ApiRole,
    /// The scoped app names (if any).
    pub scoped_apps: Option<Vec<String>>,
    /// The scoped namespaces (if any).
    pub scoped_namespaces: Option<Vec<String>>,
}

/// The scheme a workload's identity token names its subject with. Only
/// [`workload_context`] makes a principal id that starts with it: a token's
/// is `token:<digest>`, a session's `session:<name>`.
const WORKLOAD_PRINCIPAL_SCHEME: &str = "spiffe://";

impl AuthContext {
    /// What kind of principal this is, for the audit log.
    ///
    /// Read from the principal id, which the server mints, and the token's
    /// kind; never from the token's name, which anyone can choose.
    pub fn principal_kind(&self) -> crate::sesame::types::PrincipalKind {
        use crate::sesame::types::PrincipalKind;
        if self.principal_id == SYSTEM_PRINCIPAL {
            PrincipalKind::System
        } else if self.principal_id.starts_with(WORKLOAD_PRINCIPAL_SCHEME) {
            PrincipalKind::Workload
        } else {
            self.kind.into()
        }
    }
}

/// Extract the Bearer token from an Authorization header value.
pub(crate) fn extract_bearer(header_value: &str) -> Option<&str> {
    header_value.strip_prefix("Bearer ")
}

/// Authenticate a request by validating the Bearer token.
///
/// Returns the `AuthContext` if the token is valid, or an HTTP error response.
/// A token's old secret, inside the grace period after `relish token rotate`,
/// authenticates as the same token but as its own principal (F05 I3).
///
/// Every path that checks a presented token against the store comes here:
/// the bearer middleware, the `POST /ui/session` login and the registry.
/// A bearer that doesn't even look like one of our tokens is turned away by
/// a string check; any other costs one SHA-256 and a 32-byte comparison per
/// stored secret, a few microseconds in all, so it runs inline on the async
/// worker with no permit or blocking thread (#912).
pub fn authenticate(
    plaintext_token: &str,
    tokens: &[ApiToken],
) -> Result<AuthContext, (StatusCode, String)> {
    check_token(plaintext_token, tokens).map_err(TokenRefusal::response)
}

/// Why [`check_token`] turned a bearer away.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TokenRefusal {
    /// Not shaped like one of our tokens, or a reserved name's: no token
    /// list, however current, would hold it.
    Invalid,
    /// Shaped like a token, and not in this node's list. On a node cut off
    /// from the council it may be a token created since the cut (#2822).
    Unknown,
    /// In the list, and past its expiry.
    Expired,
    /// An old secret of a rotated token, past its grace period.
    Rotated,
}

impl TokenRefusal {
    /// The 401 a client sees for this refusal.
    fn response(self) -> (StatusCode, String) {
        let message = match self {
            Self::Invalid | Self::Unknown => "invalid token",
            Self::Expired => "token expired",
            Self::Rotated => "token rotated: this secret has stopped working",
        };
        (StatusCode::UNAUTHORIZED, message.to_string())
    }
}

/// What a node out of touch with the council answers, with a 503, for a
/// token it doesn't hold (#2822). It doesn't say how long the node has been
/// cut off: an unauthenticated caller has no need of the partition's timing.
/// The audit record keeps it ([`CouncilSilence`]).
pub const OUT_OF_TOUCH_MESSAGE: &str = "can't verify credentials while partitioned from the council: \
     this node can't tell whether the token was created since it lost touch; ask another node";

/// What a node answers, with a 503, while it doesn't know whether the
/// cluster has tokens: it has just joined or restarted (#3490).
pub const NO_TOKENS_YET_MESSAGE: &str = "this node doesn't have the cluster's tokens yet, \
     so it can't check who you are; try again shortly, or ask another node";

/// What a node without a council seat answers, with a 503, on a plaintext
/// cluster, where it never learns the cluster's tokens (#3490).
pub const NO_SEAT_NO_TOKENS_MESSAGE: &str = "this node can't check who you are: on a plaintext \
     cluster only council nodes have the cluster's tokens, and this node has no council seat; \
     ask a council node with --endpoint";

/// How long the node had been out of touch when it refused a token it
/// couldn't check. The auth middleware puts it on the 503 beside
/// [`RefusalReason::Unverifiable`], for the audit record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CouncilSilence(pub std::time::Duration);

/// [`authenticate`], with the reason for a refusal kept typed.
fn check_token(plaintext_token: &str, tokens: &[ApiToken]) -> Result<AuthContext, TokenRefusal> {
    if !token::looks_like_token(plaintext_token) {
        return Err(TokenRefusal::Invalid);
    }
    let (stored, matched) = match token::find_valid_token(plaintext_token, tokens) {
        Ok(found) => found,
        Err(token::TokenError::Expired) => return Err(TokenRefusal::Expired),
        Err(token::TokenError::Rotated) => return Err(TokenRefusal::Rotated),
        Err(_) => return Err(TokenRefusal::Unknown),
    };

    // Defence in depth (AUTH4): the system principal is a side-channel
    // credential the middleware accepts directly (see `auth_middleware`), never
    // a stored user token. If a token named `__system` ever reaches the store —
    // through a future write path that skips `create_token`'s guard — it must
    // still not authenticate *as* the system principal, or it would clear
    // `require_system` and skip `authorize_scoped`/`require_unscoped`.
    if is_reserved_name(&stored.name) {
        return Err(TokenRefusal::Invalid);
    }

    let principal_id = match (matched, &stored.previous_secret) {
        (token::MatchedSecret::Previous, Some(previous)) => {
            principal_for_hash(&previous.token_hash)
        }
        _ => token_principal_id(stored),
    };
    Ok(token_context(stored, principal_id))
}

/// The context a stored token authenticates as, under `principal_id`.
fn token_context(stored: &ApiToken, principal_id: String) -> AuthContext {
    // Built-in rule 1 (#1682): an agent token proposes, it never mutates.
    // Lowering its effective role here, in the one place every request is
    // authenticated, means no route has to remember the rule.
    let role = match stored.kind {
        TokenKind::Human => stored.role,
        TokenKind::Agent => ApiRole::ReadOnly,
    };
    AuthContext {
        token_name: stored.name.clone(),
        principal_id,
        role,
        kind: stored.kind,
        granted_role: stored.role,
        scoped_apps: stored.scope.apps.clone(),
        scoped_namespaces: stored.scope.namespaces.clone(),
    }
}

/// The context the stored token behind `principal_id` authenticates as,
/// its current secret or one still in its rotation grace, with its role and
/// scope as they stand in `tokens`. `None` when no stored token has that
/// principal id any more. The proposal reaper judges a policy approval as
/// its author through this, since no request carries the author's token.
pub(crate) fn context_for_principal(
    principal_id: &str,
    tokens: &[ApiToken],
) -> Option<AuthContext> {
    tokens.iter().find_map(|stored| {
        let current = token_principal_id(stored) == principal_id;
        let previous = stored
            .previous_secret
            .as_ref()
            .is_some_and(|previous| principal_for_hash(&previous.token_hash) == principal_id);
        (current || previous).then(|| token_context(stored, principal_id.to_string()))
    })
}

/// The context of the token a browser session was made from, with that
/// token's own role and scope, read from the store now, so a token revoked,
/// expired, rotated past its grace period or changed since login counts as
/// it stands. `None` when the credential is gone, and for a session made
/// from the internal service token, which is no person.
///
/// The Proposals page (#1682) uses it only to decide which decision forms
/// to show. Making a decision takes the API token itself, pasted into the
/// form: this context is never a write credential.
pub(crate) fn session_write_context(
    principal_id: &str,
    tokens: &[ApiToken],
) -> Option<AuthContext> {
    let now = std::time::SystemTime::now();
    let live = find_credential(principal_id, tokens)
        .is_some_and(|credential| credential.valid_until.is_none_or(|at| now < at));
    if !live {
        return None;
    }
    tokens
        .iter()
        .filter(|token| token.name != SYSTEM_PRINCIPAL)
        .find(|token| {
            token_principal_id(token) == principal_id
                || token.previous_secret.as_ref().is_some_and(|previous| {
                    principal_for_hash(&previous.token_hash) == principal_id
                })
        })
        .map(|token| token_context(token, principal_id.to_string()))
}

/// The stable principal id for a stored token's current secret: a digest of
/// its hash, so it names this exact credential rather than its (reusable)
/// name. A rotation changes it.
pub(crate) fn token_principal_id(token: &ApiToken) -> String {
    principal_for_hash(&token.token_hash)
}

/// The principal id of the secret behind a stored hash.
fn principal_for_hash(token_hash: &[u8]) -> String {
    let digest = ring::digest::digest(&ring::digest::SHA256, token_hash);
    format!("token:{}", hex::encode(digest.as_ref()))
}

/// A stored token secret, found by its principal id.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Credential {
    /// When the secret stops working: the token's expiry for its current
    /// secret, the end of the grace period for an old one.
    pub valid_until: Option<std::time::SystemTime>,
}

/// The stored secret that `principal_id` names, if it is still in the store:
/// a token's current secret, or its old one during the grace period after a
/// rotation.
pub(crate) fn find_credential(principal_id: &str, tokens: &[ApiToken]) -> Option<Credential> {
    tokens.iter().find_map(|token| {
        if token_principal_id(token) == principal_id {
            return Some(Credential {
                valid_until: token.expires_at,
            });
        }
        token
            .previous_secret
            .as_ref()
            .filter(|previous| principal_for_hash(&previous.token_hash) == principal_id)
            .map(|previous| Credential {
                valid_until: Some(previous.valid_until),
            })
    })
}

/// Whether the credential a browser session was created from still stands
/// (B11): the exact secret must still be in the store and working. A session
/// opened with a token's old secret ends when its grace period does. A
/// session from the internal service token holds while that token is
/// configured.
fn session_credential_is_live(
    identity: &super::session::SessionIdentity,
    tokens: &[ApiToken],
    service_token_configured: bool,
) -> bool {
    if identity.principal_id == SYSTEM_PRINCIPAL {
        return service_token_configured;
    }
    let now = std::time::SystemTime::now();
    find_credential(&identity.principal_id, tokens)
        .is_some_and(|credential| credential.valid_until.is_none_or(|at| now < at))
}

/// What a long-lived response re-checks to know the credential that opened
/// it still stands (#2399). The auth middleware puts one in the request's
/// extensions beside the [`AuthContext`] for every credential that can end:
/// a user token, a browser session and a workload JWT. The service and
/// console principals and the bootstrap window get none, so their streams
/// run as before.
#[derive(Clone)]
pub struct CredentialWatch {
    credential: WatchedCredential,
}

#[derive(Clone)]
enum WatchedCredential {
    /// A user token's secret, current or old, found by its principal id.
    Token {
        tokens: TokenStore,
        principal_id: String,
    },
    /// A browser session, which ends with its own lifetime or its token's.
    Session {
        tokens: TokenStore,
        sessions: super::session::SessionStore,
        session_id: String,
        service_token_configured: bool,
    },
    /// A credential that carries its own end, a workload JWT's `exp`.
    Until(std::time::SystemTime),
}

impl CredentialWatch {
    /// Whether the credential still authenticates, by the same rules the
    /// middleware applies to a new request.
    pub async fn is_live(&self) -> bool {
        match &self.credential {
            WatchedCredential::Token {
                tokens,
                principal_id,
            } => {
                // Copy the answer out under the read lock and drop it.
                let credential = find_credential(principal_id, &tokens.read().await);
                let now = std::time::SystemTime::now();
                credential.is_some_and(|found| found.valid_until.is_none_or(|at| now < at))
            }
            WatchedCredential::Session {
                tokens,
                sessions,
                session_id,
                service_token_configured,
            } => {
                let Some(identity) = sessions.validate(session_id).await else {
                    return false;
                };
                let tokens = tokens.read().await.clone();
                session_credential_is_live(&identity, &tokens, *service_token_configured)
            }
            WatchedCredential::Until(at) => std::time::SystemTime::now() < *at,
        }
    }
}

/// What a stream ended by [`credential_ended`] tells its client last.
pub const CREDENTIAL_ENDED_MESSAGE: &str =
    "the token that opened this stream was revoked or has expired; the stream has ended";

/// An SSE `warning` event carrying [`CREDENTIAL_ENDED_MESSAGE`]: the last
/// thing a followed log or event stream sends when its credential ends.
/// `relish logs -f` prints it to stderr.
pub fn credential_ended_warning() -> axum::body::Bytes {
    axum::body::Bytes::from(format!(
        "event: {}\ndata: {CREDENTIAL_ENDED_MESSAGE}\n\n",
        crate::ketchup::sse::WARNING_EVENT
    ))
}

/// End `response`'s body once `watch`'s credential no longer stands, after
/// sending `farewell` (a whole SSE event, as bytes). Only an event stream
/// is wrapped: an ordinary answer, a refusal or an error passes through.
pub fn end_with_credential(
    response: Response,
    watch: Option<CredentialWatch>,
    farewell: axum::body::Bytes,
) -> Response {
    let is_event_stream = response
        .headers()
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("text/event-stream"));
    if watch.is_none() || !is_event_stream {
        return response;
    }
    let (parts, body) = response.into_parts();
    let body = until_credential_ends(body.into_data_stream(), watch, Ok(farewell));
    Response::from_parts(parts, axum::body::Body::from_stream(body))
}

/// Resolve once `watch`'s credential no longer stands, re-checking every
/// [`CREDENTIAL_RECHECK_INTERVAL`]. With no watch it never resolves.
pub async fn credential_ended(watch: Option<CredentialWatch>) {
    let Some(watch) = watch else {
        return std::future::pending().await;
    };
    loop {
        tokio::time::sleep(CREDENTIAL_RECHECK_INTERVAL).await;
        if !watch.is_live().await {
            return;
        }
    }
}

/// `stream`, ended once `watch`'s credential no longer stands. When that
/// happens it yields `farewell` first, so the client can say why.
pub fn until_credential_ends<S>(
    stream: S,
    watch: Option<CredentialWatch>,
    farewell: S::Item,
) -> impl futures_util::Stream<Item = S::Item> + Send
where
    S: futures_util::Stream + Send + 'static,
    S::Item: Send + 'static,
{
    use futures_util::StreamExt as _;
    let state = (
        stream.boxed(),
        Box::pin(credential_ended(watch)),
        Some(farewell),
    );
    futures_util::stream::unfold(state, |(mut stream, mut ended, farewell)| async move {
        // `None` means the farewell went out: the stream is over.
        let farewell = farewell?;
        tokio::select! {
            item = stream.next() => item.map(|item| (item, (stream, ended, Some(farewell)))),
            () = &mut ended => Some((farewell, (stream, ended, None))),
        }
    })
}
/// Check that the authenticated context has sufficient role.
pub fn require_role(ctx: &AuthContext, required: ApiRole) -> Result<(), (StatusCode, String)> {
    token::check_role(ctx.role, required).map_err(|_| {
        if ctx.kind == TokenKind::Agent {
            return (
                StatusCode::FORBIDDEN,
                format!(
                    "an agent token can't change the cluster directly (this route requires the \
                     {required} role); propose the change with `relish agent propose`"
                ),
            );
        }
        (
            StatusCode::FORBIDDEN,
            format!("insufficient permissions: requires {} role", required),
        )
    })
}

/// The role check for the proposal and lease write routes (#1682), which
/// an agent token may call with the role it was granted. Refuses the
/// internal system principal, like [`authorize_user`].
#[allow(clippy::result_large_err)]
pub fn authorize_proposer(ctx: Option<&AuthContext>, required: ApiRole) -> Result<(), Response> {
    let Some(ctx) = ctx else {
        return Ok(());
    };
    if ctx.token_name == SYSTEM_PRINCIPAL {
        return Err((
            StatusCode::FORBIDDEN,
            "the internal service principal may not propose changes",
        )
            .into_response());
    }
    token::check_role(ctx.granted_role, required).map_err(|_| {
        (
            StatusCode::FORBIDDEN,
            format!("insufficient permissions: requires {required} role"),
        )
            .into_response()
    })
}

/// The `AuthContext` for the internal service principal (Admin-equivalent).
pub(crate) fn system_context() -> AuthContext {
    AuthContext {
        token_name: SYSTEM_PRINCIPAL.to_string(),
        principal_id: SYSTEM_PRINCIPAL.to_string(),
        role: ApiRole::Admin,
        kind: crate::sesame::types::TokenKind::Human,
        granted_role: ApiRole::Admin,
        scoped_apps: None,
        scoped_namespaces: None,
    }
}

/// The `AuthContext` for the appliance console (#2150): read-only and
/// unscoped, so the screen can show the whole cluster and change nothing.
pub(crate) fn console_context() -> AuthContext {
    AuthContext {
        token_name: CONSOLE_PRINCIPAL.to_string(),
        principal_id: CONSOLE_PRINCIPAL.to_string(),
        role: ApiRole::ReadOnly,
        kind: crate::sesame::types::TokenKind::Human,
        granted_role: ApiRole::ReadOnly,
        scoped_apps: None,
        scoped_namespaces: None,
    }
}

/// Whether `context` is the appliance console's, as the middleware makes
/// it from the console token. No stored token can take the reserved name
/// ([`is_reserved_name`]), and a workload's name always has a `workload:`
/// prefix, so the name alone tells.
pub(crate) fn is_console(context: &AuthContext) -> bool {
    context.principal_id == CONSOLE_PRINCIPAL && context.token_name == CONSOLE_PRINCIPAL
}

/// The console principal once the fault route has admitted one of its
/// kills (#2151): a `Deployer` for that one request, so the rest of the
/// route (the server's test policy, Smoker's rails, the audit record)
/// treats it as it treats `relish fault kill`. Only
/// `bun::api::faults` makes one, after checking the cluster's
/// `[appliance] console_chaos` and the request's shape.
pub(crate) fn console_kill_context() -> AuthContext {
    AuthContext {
        role: ApiRole::Deployer,
        granted_role: ApiRole::Deployer,
        ..console_context()
    }
}

/// Constant-time comparison of two token strings, to avoid leaking the service
/// token byte-by-byte through response timing. The length is not secret (all
/// tokens share the fixed `rbrg_` + 64-hex shape), so an early length check is
/// fine; the byte comparison itself is constant-time.
pub(crate) fn tokens_equal(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Axum middleware that enforces Bearer token authentication.
///
/// Bypasses when the cluster has no user tokens (the bootstrap window: a fresh
/// cluster is open until the operator creates the first token). A cluster node
/// that doesn't know whether it has any refuses with a 503 instead (#3490).
/// The internal
/// service token, if present, is accepted as the system principal and does not
/// count towards that check. Route-level exemptions (health, UI, JWKS) are
/// handled by the router, not here.
///
/// Inserts an `AuthContext` extension into the request on success.
pub async fn auth_middleware(
    axum::extract::State(state): axum::extract::State<AuthState>,
    mut request: Request,
    next: Next,
) -> Response {
    let bearer = request
        .headers()
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(extract_bearer);

    // The service token is a system principal, accepted even during the
    // bootstrap window so internal fan-out works from the first moment.
    if let (Some(bearer), Some(service)) = (bearer, state.service_token.as_deref())
        && tokens_equal(bearer, service)
    {
        request.extensions_mut().insert(system_context());
        return next.run(request).await;
    }

    // The appliance console's token: read-only, whoever holds it.
    if let (Some(bearer), Some(console)) = (bearer, state.console_token.as_deref())
        && tokens_equal(bearer, console)
    {
        request.extensions_mut().insert(console_context());
        return next.run(request).await;
    }

    // Snapshot the token store under the read lock, then drop it (AUTH5), so
    // a Raft-driven token refresh (a writer) never queues behind requests.
    // The lock is released before the handler runs, which can be slow.
    let tokens = {
        let guard = state.tokens.read().await;
        guard.clone()
    };

    // No user tokens configured yet: allow all (pre-init / single-node mode).
    if tokens.is_empty() {
        if let Some(refusal) = refuse_without_tokens(&state).await {
            return refusal;
        }
        return next.run(request).await;
    }

    if let Some(bearer_token) = bearer {
        // A workload-identity JWT (three dot-separated parts) authenticates the
        // presenting workload as itself, confined read-only to its own
        // app/namespace. Tried before the API token path because a JWT can
        // never match an `rbrg_` hash, and skipped when no verifier is set.
        if let Some(verifier) = &state.jwt_verifier
            && looks_like_jwt(bearer_token)
            && let Some(claims) = verifier.verify(bearer_token)
        {
            request.extensions_mut().insert(CredentialWatch {
                credential: WatchedCredential::Until(
                    std::time::UNIX_EPOCH + std::time::Duration::from_secs(claims.exp),
                ),
            });
            request.extensions_mut().insert(workload_context(&claims));
            return next.run(request).await;
        }
        return match check_token(bearer_token, &tokens) {
            Ok(ctx) => {
                record_token_use(&state.last_used, &ctx.principal_id).await;
                request.extensions_mut().insert(CredentialWatch {
                    credential: WatchedCredential::Token {
                        tokens: Arc::clone(&state.tokens),
                        principal_id: ctx.principal_id.clone(),
                    },
                });
                request.extensions_mut().insert(ctx);
                next.run(request).await
            }
            Err(refusal) => refuse_token(&state, refusal),
        };
    }

    // No bearer: fall back to a browser session cookie. A valid session
    // authenticates as a read-only principal (see `session` module), but only
    // while the token it came from is still in the store and unexpired (B11):
    // revoking a token must end its browser sessions too, and a same-name
    // reissue is a different credential that never revives them.
    let session_id = request
        .headers()
        .get("cookie")
        .and_then(|v| v.to_str().ok())
        .and_then(super::session::session_id_from_cookie_header)
        .map(str::to_string);
    if let Some(id) = session_id
        && let Some(identity) = state.sessions.validate(&id).await
    {
        if session_credential_is_live(&identity, &tokens, state.service_token.is_some()) {
            // A dashboard session is its token at work, too.
            record_token_use(&state.last_used, &identity.principal_id).await;
            request.extensions_mut().insert(CredentialWatch {
                credential: WatchedCredential::Session {
                    tokens: Arc::clone(&state.tokens),
                    sessions: state.sessions.clone(),
                    session_id: id.clone(),
                    service_token_configured: state.service_token.is_some(),
                },
            });
            request
                .extensions_mut()
                .insert(readonly_session_context(&identity));
            // Only the proposal decision forms read this (#1682).
            request
                .extensions_mut()
                .insert(super::session::BrowserSession {
                    principal_id: identity.principal_id.clone(),
                    csrf_token: super::session::csrf_token_for(&id),
                });
            return next.run(request).await;
        }
        state.sessions.remove(&id).await;
    }

    // Unauthenticated. A browser navigating to a page gets redirected to the
    // login form; an API client gets a plain 401.
    if wants_html(&request) {
        return axum::response::Redirect::to("/ui/login").into_response();
    }
    (StatusCode::UNAUTHORIZED, "missing authorization header").into_response()
}

/// The refusal of a node whose token list is empty but which can't tell
/// that the cluster has no tokens (#3490); `None` when the API is open.
///
/// A node outside a cluster has no council to ask, and a development cluster
/// without a master key has no service token: both stay open until their
/// first token. The council is asked, not only this node's list, because the
/// list follows the council's state a moment later.
async fn refuse_without_tokens(state: &AuthState) -> Option<Response> {
    let council = state.council.as_ref()?;
    if state.service_token.is_none() || council.knows_no_token_exists().await {
        return None;
    }
    let message = if state.plaintext_cluster && !council.has_council_seat() {
        NO_SEAT_NO_TOKENS_MESSAGE
    } else {
        NO_TOKENS_YET_MESSAGE
    };
    let mut response = (StatusCode::SERVICE_UNAVAILABLE, message).into_response();
    // The audit layer records and rate-limits it like a 401.
    response
        .extensions_mut()
        .insert(RefusalReason::Unverifiable);
    Some(response)
}

/// The answer to a bearer [`check_token`] refused.
///
/// A token this node's list doesn't hold is invalid only if the list is
/// current. A node out of touch with the council can't know a token
/// created since it lost touch, so it answers 503 and says why (#2822).
/// Either way the request is refused: only the status and the reason
/// change.
fn refuse_token(state: &AuthState, refusal: TokenRefusal) -> Response {
    if refusal == TokenRefusal::Unknown
        && let Some(council) = &state.council
        && let Some(silent_for) = council.out_of_touch_for()
    {
        let mut response = (StatusCode::SERVICE_UNAVAILABLE, OUT_OF_TOUCH_MESSAGE).into_response();
        // The audit layer records and rate-limits it like a 401.
        response
            .extensions_mut()
            .insert(RefusalReason::Unverifiable);
        response.extensions_mut().insert(CouncilSilence(silent_for));
        return response;
    }
    refusal.response().into_response()
}

/// The `AuthContext` for a browser session: always read-only, so a request
/// riding a stolen or forged cookie can read the dashboard but never mutate.
/// The dashboard's proposal decisions (#1682) aren't an exception: they act
/// as an API token the person pastes into the form, never as the cookie.
///
/// The originating token's **scope** is preserved (C3): a token confined to one
/// app/namespace stays confined when it rides a session cookie, so exchanging
/// it at `/ui/session` cannot widen it to cluster-wide reads.
pub(crate) fn readonly_session_context(identity: &super::session::SessionIdentity) -> AuthContext {
    AuthContext {
        token_name: identity.token_name.clone(),
        principal_id: format!("session:{}", identity.token_name),
        role: ApiRole::ReadOnly,
        kind: crate::sesame::types::TokenKind::Human,
        granted_role: ApiRole::ReadOnly,
        scoped_apps: identity.scope.apps.clone(),
        scoped_namespaces: identity.scope.namespaces.clone(),
    }
}

/// Cheap shape check: does the bearer look like a compact JWS (three
/// non-empty dot-separated segments)? Used only to route a bearer to the JWT
/// verifier instead of the API token path; the real check is the signature.
fn looks_like_jwt(candidate: &str) -> bool {
    let mut parts = candidate.split('.');
    let ok = matches!((parts.next(), parts.next(), parts.next()), (Some(a), Some(b), Some(c)) if !a.is_empty() && !b.is_empty() && !c.is_empty());
    ok && parts.next().is_none()
}

/// The `AuthContext` for a verified workload-identity JWT: read-only and
/// confined to the workload's own app and namespace, so a workload can read its
/// own resources through the API but never mutate or reach another tenant's.
fn workload_context(claims: &super::types::WorkloadJwtClaims) -> AuthContext {
    AuthContext {
        token_name: format!("workload:{}/{}", claims.namespace, claims.app),
        principal_id: claims.sub.clone(),
        role: ApiRole::ReadOnly,
        kind: crate::sesame::types::TokenKind::Human,
        granted_role: ApiRole::ReadOnly,
        scoped_apps: Some(vec![claims.app.clone()]),
        scoped_namespaces: Some(vec![claims.namespace.clone()]),
    }
}

/// Whether the request prefers an HTML response (a browser navigation).
fn wants_html(request: &Request) -> bool {
    request
        .headers()
        .get("accept")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|a| a.contains("text/html"))
}

/// Role check for handlers that receive an optional `AuthContext`.
///
/// `None` (the bootstrap window, where the middleware inserted no context) is
/// allowed — enforcement only kicks in once user tokens exist. Otherwise the
/// context's role must satisfy `required`.
#[allow(clippy::result_large_err)]
pub fn authorize(ctx: Option<&AuthContext>, required: ApiRole) -> Result<(), Response> {
    match ctx {
        None => Ok(()),
        Some(ctx) => {
            require_role(ctx, required).map_err(|(status, msg)| (status, msg).into_response())
        }
    }
}

/// Like [`authorize`], but refuses the internal **system principal** (AUTH4).
///
/// The service token (`__system`) exists only for node-to-node fan-out, which
/// lands on `System`-tagged routes guarded by [`require_system`]. A shared,
/// cluster-wide Admin credential handed to every node is a lateral-movement
/// risk: steal it off one node and you can mint user tokens or rotate secrets
/// on the whole cluster. So the genuinely user-facing management routes (token
/// create/list/revoke, secret rotate, identity sign, chaos, fault) authorise
/// through this helper, which grants the role check to real users but never to
/// `__system`. Node fan-out doesn't call these routes, so nothing breaks.
#[allow(clippy::result_large_err)]
pub fn authorize_user(ctx: Option<&AuthContext>, required: ApiRole) -> Result<(), Response> {
    if let Some(ctx) = ctx
        && ctx.token_name == SYSTEM_PRINCIPAL
    {
        return Err((
            StatusCode::FORBIDDEN,
            "the internal service principal may not call user-management routes",
        )
            .into_response());
    }
    authorize(ctx, required)
}

/// Enforce a token's app/namespace scope on a specific target (AUTH1).
///
/// The role check answers "may this caller deploy at all?"; this answers "may
/// this caller deploy *this app in this namespace*?". A `Deployer` scoped to
/// namespace `a` presenting a request against namespace `b` clears the role
/// gate but fails here with 403. An unscoped token (no `apps`/`namespaces`
/// restriction) allows everything, so the common case is unaffected.
///
/// Call it *after* the role check in every handler that mutates a named
/// app/namespace. Pre-init requests (`None`) and the system principal pass:
/// the former has no scope to enforce, the latter is already confined to
/// node-to-node routes by [`authorize_user`].
#[allow(clippy::result_large_err)]
pub fn authorize_scoped(
    ctx: Option<&AuthContext>,
    app: &str,
    namespace: &str,
) -> Result<(), Response> {
    let Some(ctx) = ctx else {
        return Ok(());
    };
    if ctx.token_name == SYSTEM_PRINCIPAL {
        return Ok(());
    }
    let scope = TokenScope {
        apps: ctx.scoped_apps.clone(),
        namespaces: ctx.scoped_namespaces.clone(),
    };
    if scope.allows(app, namespace) {
        Ok(())
    } else {
        Err(scope_refusal(format!(
            "token scope does not allow {app} in namespace {namespace}"
        )))
    }
}

/// Why the API refused a request, as the audit log records it (#798).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefusalReason {
    /// No credential, or one the node doesn't know (401).
    Unauthenticated,
    /// The caller's role or `[permission]` block doesn't allow it (403).
    Forbidden,
    /// A scoped token reached outside its apps or namespaces (403).
    Scope,
    /// A caller this node can't check (503): it's out of touch with the
    /// council and can't tell whether a token it doesn't hold is new
    /// (#2822), or it doesn't have the cluster's tokens yet (#3490).
    Unverifiable,
}

impl RefusalReason {
    /// Whether `response` is a refusal the audit layer records: a 401, a
    /// 403, or the 503 of a token a node out of touch couldn't check.
    pub fn is_refusal(response: &Response) -> bool {
        match response.status() {
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => true,
            StatusCode::SERVICE_UNAVAILABLE => {
                response.extensions().get::<RefusalReason>() == Some(&RefusalReason::Unverifiable)
            }
            _ => false,
        }
    }
}

impl RefusalReason {
    /// The stable name the audit record carries.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unauthenticated => "unauthenticated",
            Self::Forbidden => "forbidden",
            Self::Scope => "scope",
            Self::Unverifiable => "unverifiable",
        }
    }
}

/// A 403 for a token whose scope doesn't cover the target. The response
/// carries [`RefusalReason::Scope`] as an extension, so the audit layer can
/// tell it from a role refusal without parsing the message.
pub fn scope_refusal(message: impl Into<String>) -> Response {
    let mut response = (StatusCode::FORBIDDEN, message.into()).into_response();
    response.extensions_mut().insert(RefusalReason::Scope);
    response
}

/// Authorise one resolved workload before any desired write or dispatch.
/// Scope is checked first, then Deploy, then HostExec for host binaries,
/// scripts and host-path sources.
/// The caller supplies its authoritative permission snapshot and still owns
/// role, lease, resource validation and transport admission.
#[allow(clippy::result_large_err)]
pub fn authorize_workload(
    ctx: Option<&AuthContext>,
    app: &str,
    namespace: &str,
    host_execution: bool,
    permissions: &std::collections::BTreeMap<String, crate::config::PermissionSpec>,
) -> Result<(), Response> {
    authorize_scoped(ctx, app, namespace)?;
    authorize_permission(
        ctx,
        crate::config::PermissionAction::Deploy,
        app,
        namespace,
        permissions,
    )?;
    if host_execution {
        authorize_permission(
            ctx,
            crate::config::PermissionAction::HostExec,
            app,
            namespace,
            permissions,
        )?;
    }
    Ok(())
}

/// Enforce a principal's `[permission]` spec on a specific action + target.
///
/// Permissions are an **additional** allow-list keyed by token name, layered on
/// top of the role and scope checks — they can restrict a principal to named
/// actions/apps/namespaces but never grant beyond its role. The rules:
///
/// - A pre-init request (`None`) or the system principal passes untouched.
/// - A principal with **no** spec is governed by role + scope alone, so
///   permissions are opt-in: defining none preserves today's behaviour.
/// - A principal **with** a spec must have it grant `(action, app, namespace)`,
///   or the request is refused with 403.
///
/// Call it *after* the role and scope checks in a gated handler, passing the
/// replicated permission map (`DesiredState.permissions`).
#[allow(clippy::result_large_err)]
pub fn authorize_permission(
    ctx: Option<&AuthContext>,
    action: crate::config::PermissionAction,
    app: &str,
    namespace: &str,
    permissions: &std::collections::BTreeMap<String, crate::config::PermissionSpec>,
) -> Result<(), Response> {
    let Some(ctx) = ctx else {
        return Ok(());
    };
    if ctx.token_name == SYSTEM_PRINCIPAL {
        return Ok(());
    }
    let Some(spec) = permissions.get(&ctx.token_name) else {
        return Ok(());
    };
    if spec.allows(action, app, namespace) {
        Ok(())
    } else {
        Err((
            StatusCode::FORBIDDEN,
            format!(
                "permission for {:?} does not grant {} on {app} in namespace {namespace}",
                ctx.token_name,
                action.as_str()
            ),
        )
            .into_response())
    }
}

/// Enforce a principal's `[permission]` spec on a **cluster-wide** action.
///
/// The per-app twin of this is [`authorize_permission`]. Some routes name no
/// app (raw log SQL, the metric store, token management, upgrades), so the
/// only grant that can cover them is one for every app in every namespace
/// (see [`crate::config::PermissionSpec::allows_cluster_wide`]). The bypasses
/// match [`authorize_permission`]: pre-init, the system principal, and a
/// principal with no spec all pass, so permissions stay opt-in.
#[allow(clippy::result_large_err)]
pub fn authorize_cluster_permission(
    ctx: Option<&AuthContext>,
    action: crate::config::PermissionAction,
    permissions: &std::collections::BTreeMap<String, crate::config::PermissionSpec>,
) -> Result<(), Response> {
    let Some(ctx) = ctx else {
        return Ok(());
    };
    if ctx.token_name == SYSTEM_PRINCIPAL {
        return Ok(());
    }
    let Some(spec) = permissions.get(&ctx.token_name) else {
        return Ok(());
    };
    if spec.allows_cluster_wide(action) {
        Ok(())
    } else {
        Err((
            StatusCode::FORBIDDEN,
            format!(
                "permission for {:?} does not grant {} across the cluster",
                ctx.token_name,
                action.as_str()
            ),
        )
            .into_response())
    }
}

/// Require a token whose scope covers the **whole cluster**.
///
/// Some endpoints take no app or namespace to check a scope against —
/// `/v1/logs/sql` runs operator-supplied SQL over the node's entire `logs`
/// table. There is no safe way to rewrite an arbitrary query into a
/// tenant-filtered one, so rather than pretend, a scoped token is refused
/// outright and pointed at the per-app endpoint that *can* filter (C3).
///
/// An unauthenticated context passes through for the same reason
/// [`authorize`] does: the bootstrap window is handled by the middleware,
/// not here.
#[allow(clippy::result_large_err)]
pub fn require_unscoped(ctx: Option<&AuthContext>) -> Result<(), Response> {
    let Some(ctx) = ctx else {
        return Ok(());
    };
    if ctx.token_name == SYSTEM_PRINCIPAL {
        return Ok(());
    }
    if ctx.scoped_apps.is_none() && ctx.scoped_namespaces.is_none() {
        return Ok(());
    }
    Err(scope_refusal(
        "this endpoint requires cluster-wide authority; scoped tokens cannot use it",
    ))
}

/// Require the internal **system principal** — the caller must have presented
/// the cluster service token.
///
/// This guards node-to-node endpoints (batch/build run and report) that only
/// another cluster node should ever call. Unlike [`authorize`], it does **not**
/// pass through on `None`: a request that arrives with no authenticated
/// context (including the bootstrap window) is refused, because these routes
/// are never part of first-run setup — they exist only once a cluster, and its
/// service token, exist. A dashboard session made from the service token is
/// refused as well (see [`is_system_principal`]): it is read-only.
#[allow(clippy::result_large_err)]
pub fn require_system(ctx: Option<&AuthContext>) -> Result<(), Response> {
    match ctx {
        Some(ctx) if is_system_principal(ctx) => Ok(()),
        _ => Err((
            StatusCode::FORBIDDEN,
            "internal endpoint: cluster node identity required",
        )
            .into_response()),
    }
}

/// Whether `ctx` is the internal system principal itself: a caller that
/// presented the service token as a bearer.
///
/// Both fields must match. A browser session made from the service token
/// keeps its *name* (`token_name == SYSTEM_PRINCIPAL`) but has a `session:`
/// principal id and a read-only role, so it never counts as a cluster node.
pub fn is_system_principal(ctx: &AuthContext) -> bool {
    ctx.token_name == SYSTEM_PRINCIPAL && ctx.principal_id == SYSTEM_PRINCIPAL
}

/// Build a GET request builder, attaching a `Bearer` token when present.
///
/// Cross-node fan-out uses this to present the internal service token to peers,
/// so their auth layer accepts the call as the system principal.
pub fn bearer_get(
    client: &reqwest::Client,
    url: &str,
    token: Option<&str>,
) -> reqwest::RequestBuilder {
    match token {
        Some(t) => client.get(url).bearer_auth(t),
        None => client.get(url),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sesame::token::create_token;
    use crate::sesame::types::TokenScope;
    use std::time::{Duration, SystemTime};

    fn token_watch(tokens: &TokenStore, token: &ApiToken) -> CredentialWatch {
        CredentialWatch {
            credential: WatchedCredential::Token {
                tokens: Arc::clone(tokens),
                principal_id: token_principal_id(token),
            },
        }
    }

    /// A rotation with a grace period keeps the old secret working until
    /// the grace ends, so a stream opened with it must keep running too.
    #[tokio::test]
    async fn a_watched_old_secret_stays_live_through_its_grace_period() {
        let created = create_token("ci", ApiRole::ReadOnly, TokenScope::default(), None).unwrap();
        let old = created.token.clone();
        let mut rotated = created.token.clone();
        let rotation = crate::sesame::token::rotate_token(
            &created.token,
            SystemTime::now(),
            Duration::from_secs(60),
        )
        .unwrap();
        crate::sesame::token::apply_rotation(&mut rotated, &rotation.rotation);
        let tokens = new_token_store();
        *tokens.write().await = vec![rotated.clone()];
        let watch = token_watch(&tokens, &old);
        assert!(
            watch.is_live().await,
            "the old secret is still in its grace"
        );

        if let Some(previous) = tokens.write().await[0].previous_secret.as_mut() {
            previous.valid_until = SystemTime::now() - Duration::from_secs(1);
        }
        assert!(!watch.is_live().await, "the grace period is over");
    }

    /// Only an event stream is cut: an ordinary answer passes through
    /// whole, and a revoked token's event stream ends with the farewell.
    #[tokio::test]
    async fn end_with_credential_cuts_only_an_event_stream() {
        use http_body_util::BodyExt as _;

        let created = create_token("r", ApiRole::ReadOnly, TokenScope::default(), None).unwrap();
        let tokens = new_token_store();
        *tokens.write().await = vec![created.token.clone()];
        let watch = token_watch(&tokens, &created.token);
        tokens.write().await.clear();

        let plain = end_with_credential(
            "answer".into_response(),
            Some(watch.clone()),
            credential_ended_warning(),
        );
        let body = plain.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(&body[..], b"answer");

        // An event stream that never ends by itself.
        let endless = futures_util::stream::pending::<Result<axum::body::Bytes, std::io::Error>>();
        let response = Response::builder()
            .header(axum::http::header::CONTENT_TYPE, "text/event-stream")
            .body(axum::body::Body::from_stream(endless))
            .unwrap();
        let cut = end_with_credential(response, Some(watch), credential_ended_warning());
        let body = tokio::time::timeout(Duration::from_secs(10), cut.into_body().collect())
            .await
            .expect("the stream outlived its revoked token")
            .unwrap()
            .to_bytes();
        let text = String::from_utf8(body.to_vec()).unwrap();
        assert!(text.starts_with("event: warning\n"), "{text}");
        assert!(text.contains(CREDENTIAL_ENDED_MESSAGE), "{text}");
    }

    /// Every audit record says what kind of principal acted (#1682's
    /// design), read from what the API already knows about the caller: the
    /// token's kind, or the node's own service principal, or a workload's
    /// SPIFFE identity. A token's name can't fake any of these.
    #[test]
    fn each_caller_has_the_principal_kind_its_credential_says() {
        use crate::sesame::types::{PrincipalKind, TokenKind};
        let person = create_token("alice", ApiRole::Admin, TokenScope::default(), None).unwrap();
        let mut robot =
            create_token("holmes", ApiRole::Deployer, TokenScope::default(), None).unwrap();
        robot.token.kind = TokenKind::Agent;
        let disguised = create_token(
            "workload:shop/web",
            ApiRole::Admin,
            TokenScope::default(),
            None,
        )
        .unwrap();
        let tokens = vec![
            person.token.clone(),
            robot.token.clone(),
            disguised.token.clone(),
        ];
        let kind = |plaintext: &str| authenticate(plaintext, &tokens).unwrap().principal_kind();
        assert_eq!(kind(&person.plaintext), PrincipalKind::Human);
        assert_eq!(kind(&robot.plaintext), PrincipalKind::Agent);
        assert_eq!(kind(&disguised.plaintext), PrincipalKind::Human);
        assert_eq!(system_context().principal_kind(), PrincipalKind::System);
        let claims = crate::sesame::types::WorkloadJwtClaims {
            iss: "https://test.reliaburger.dev".to_string(),
            sub: "spiffe://test/ns/shop/app/web".to_string(),
            aud: vec!["spiffe://test".to_string()],
            exp: 0,
            iat: 0,
            namespace: "shop".to_string(),
            app: "web".to_string(),
            cluster: "test".to_string(),
            node: "node-01".to_string(),
            instance: "web-g1-0".to_string(),
        };
        assert_eq!(
            workload_context(&claims).principal_kind(),
            PrincipalKind::Workload
        );
        let session = readonly_session_context(&super::super::session::SessionIdentity {
            token_name: "alice".to_string(),
            principal_id: token_principal_id(&person.token),
            scope: TokenScope::default(),
        });
        assert_eq!(session.principal_kind(), PrincipalKind::Human);
    }

    #[test]
    fn authenticate_valid_token() {
        let created = create_token("test", ApiRole::Admin, TokenScope::default(), None).unwrap();
        let tokens = vec![created.token.clone()];

        let ctx = authenticate(&created.plaintext, &tokens).unwrap();
        assert_eq!(ctx.token_name, "test");
        assert_eq!(ctx.role, ApiRole::Admin);
    }

    #[test]
    fn authenticate_wrong_token_returns_401() {
        let created = create_token("test", ApiRole::Admin, TokenScope::default(), None).unwrap();
        let tokens = vec![created.token];

        let err = authenticate("rbrg_wrong_token", &tokens).unwrap_err();
        assert_eq!(err.0, StatusCode::UNAUTHORIZED);
    }

    #[test]
    fn authenticate_expired_token_returns_401() {
        let expired = SystemTime::now() - Duration::from_secs(60);
        let created =
            create_token("test", ApiRole::Admin, TokenScope::default(), Some(expired)).unwrap();
        let tokens = vec![created.token];

        let err = authenticate(&created.plaintext, &tokens).unwrap_err();
        assert_eq!(err.0, StatusCode::UNAUTHORIZED);
        assert!(err.1.contains("expired"));
    }

    /// `created` rotated now with `grace`: the new plaintext and the token.
    fn rotate(created: &crate::sesame::token::CreatedToken, grace: Duration) -> (String, ApiToken) {
        let rotation =
            crate::sesame::token::rotate_token(&created.token, SystemTime::now(), grace).unwrap();
        let mut token = created.token.clone();
        crate::sesame::token::apply_rotation(&mut token, &rotation.rotation);
        (rotation.plaintext, token)
    }

    /// F05 I3: the old secret is its own principal, so what it opened
    /// (sessions, last use) ends with it rather than following the name.
    #[test]
    fn the_old_secret_authenticates_as_its_own_principal_during_the_grace_period() {
        let created = create_token("ci", ApiRole::Deployer, TokenScope::default(), None).unwrap();
        let (new_secret, token) = rotate(&created, Duration::from_secs(3_600));
        let tokens = vec![token.clone()];

        let old = authenticate(&created.plaintext, &tokens).unwrap();
        let new = authenticate(&new_secret, &tokens).unwrap();
        assert_eq!(old.token_name, "ci");
        assert_eq!(new.token_name, "ci");
        assert_eq!(old.principal_id, token_principal_id(&created.token));
        assert_eq!(new.principal_id, token_principal_id(&token));
        assert_ne!(old.principal_id, new.principal_id);
    }

    #[test]
    fn an_old_secret_past_its_grace_period_gets_401_saying_it_was_rotated() {
        let created = create_token("ci", ApiRole::Deployer, TokenScope::default(), None).unwrap();
        let (_, mut token) = rotate(&created, Duration::from_secs(3_600));
        if let Some(previous) = token.previous_secret.as_mut() {
            previous.valid_until = SystemTime::now() - Duration::from_secs(1);
        }
        let err = authenticate(&created.plaintext, &[token]).unwrap_err();
        assert_eq!(err.0, StatusCode::UNAUTHORIZED);
        assert!(err.1.contains("rotated"), "{}", err.1);
    }

    #[tokio::test]
    async fn a_session_opened_with_the_old_secret_ends_with_its_grace_period() {
        let created = create_token("u", ApiRole::ReadOnly, TokenScope::default(), None).unwrap();
        let (_, token) = rotate(&created, Duration::from_secs(3_600));
        let store = new_token_store();
        store.write().await.push(token);
        let state = AuthState::new(store.clone(), None);
        // The login handler keys a session by the principal that logged in.
        let identity = super::super::session::SessionIdentity {
            token_name: "u".to_string(),
            principal_id: token_principal_id(&created.token),
            scope: TokenScope::default(),
        };
        let id = state.sessions.create(identity, None).await.id;
        assert_eq!(cookie_status(&state, &id).await, StatusCode::OK);

        if let Some(previous) = store.write().await[0].previous_secret.as_mut() {
            previous.valid_until = SystemTime::now() - Duration::from_secs(1);
        }
        assert_eq!(cookie_status(&state, &id).await, StatusCode::UNAUTHORIZED);
        assert!(state.sessions.validate(&id).await.is_none());
    }

    #[test]
    fn credential_validity_is_the_grace_end_for_an_old_secret() {
        let created = create_token("u", ApiRole::ReadOnly, TokenScope::default(), None).unwrap();
        let (_, token) = rotate(&created, Duration::from_secs(3_600));
        let grace_end = token.previous_secret.as_ref().map(|p| p.valid_until);
        let tokens = [token.clone()];
        let old = find_credential(&token_principal_id(&created.token), &tokens).unwrap();
        assert_eq!(old.valid_until, grace_end);
        let new = find_credential(&token_principal_id(&token), &tokens).unwrap();
        assert_eq!(new.valid_until, None);
    }

    #[test]
    fn require_role_admin_passes() {
        let ctx = AuthContext {
            token_name: "admin-token".to_string(),
            principal_id: "token:admin".to_string(),
            role: ApiRole::Admin,
            kind: crate::sesame::types::TokenKind::Human,
            granted_role: ApiRole::Admin,
            scoped_apps: None,
            scoped_namespaces: None,
        };
        require_role(&ctx, ApiRole::Admin).unwrap();
        require_role(&ctx, ApiRole::Deployer).unwrap();
        require_role(&ctx, ApiRole::ReadOnly).unwrap();
    }

    #[test]
    fn require_role_readonly_rejects_deployer() {
        let ctx = AuthContext {
            token_name: "ro-token".to_string(),
            principal_id: "token:readonly".to_string(),
            role: ApiRole::ReadOnly,
            kind: crate::sesame::types::TokenKind::Human,
            granted_role: ApiRole::ReadOnly,
            scoped_apps: None,
            scoped_namespaces: None,
        };
        let err = require_role(&ctx, ApiRole::Deployer).unwrap_err();
        assert_eq!(err.0, StatusCode::FORBIDDEN);
    }

    #[test]
    fn extract_bearer_token() {
        assert_eq!(extract_bearer("Bearer abc123"), Some("abc123"));
        assert_eq!(extract_bearer("Basic abc123"), None);
        assert_eq!(extract_bearer("bearer abc123"), None);
    }

    #[test]
    fn authorize_allows_when_no_context_present() {
        assert!(authorize(None, ApiRole::Admin).is_ok());
    }

    #[test]
    fn authorize_allows_system_principal_for_admin_routes() {
        let ctx = system_context();
        assert!(authorize(Some(&ctx), ApiRole::Admin).is_ok());
    }

    #[test]
    fn authorize_rejects_deployer_context_on_admin_route() {
        let ctx = AuthContext {
            token_name: "dep".to_string(),
            principal_id: "token:deployer".to_string(),
            role: ApiRole::Deployer,
            kind: crate::sesame::types::TokenKind::Human,
            granted_role: ApiRole::Deployer,
            scoped_apps: None,
            scoped_namespaces: None,
        };
        let err = authorize(Some(&ctx), ApiRole::Admin).unwrap_err();
        assert_eq!(err.status(), StatusCode::FORBIDDEN);
    }

    // --- middleware behaviour ---

    use axum::body::Body;
    use axum::routing::get;
    use axum::{Router, middleware::from_fn_with_state};
    use tower::ServiceExt as _;

    fn guarded_router(state: AuthState) -> Router {
        Router::new()
            .route("/x", get(|| async { "ok" }))
            .layer(from_fn_with_state(state, auth_middleware))
    }

    async fn status_of(router: Router, header: Option<&str>) -> StatusCode {
        let mut req = axum::http::Request::builder().uri("/x");
        if let Some(h) = header {
            req = req.header("authorization", h);
        }
        router
            .oneshot(req.body(Body::empty()).unwrap())
            .await
            .unwrap()
            .status()
    }

    /// Send a request with the given headers, returning the whole response.
    async fn respond(router: Router, headers: &[(&str, &str)]) -> Response {
        let mut req = axum::http::Request::builder().uri("/x");
        for (k, v) in headers {
            req = req.header(*k, *v);
        }
        router
            .oneshot(req.body(Body::empty()).unwrap())
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn middleware_bypasses_when_no_user_tokens() {
        let state = AuthState::new(new_token_store(), Some("rbrg_service".to_string()));
        assert_eq!(status_of(guarded_router(state), None).await, StatusCode::OK);
    }

    /// A cluster node that has applied nothing and heard from nobody, as one
    /// that has just joined or restarted.
    async fn council_node() -> Arc<crate::council::CouncilNode> {
        use crate::council::log_store::MemLogStore;
        use crate::council::network::{InMemoryRaftNetworkFactory, InMemoryRaftRouter};
        use crate::council::state_machine::CouncilStateMachine;
        use crate::council::types::CouncilConfig;

        let router = InMemoryRaftRouter::new();
        let node = crate::council::CouncilNode::new(
            1,
            CouncilConfig::default(),
            InMemoryRaftNetworkFactory::new(1, router.clone()),
            MemLogStore::new(),
            CouncilStateMachine::new(),
            None,
        )
        .await
        .unwrap();
        router.register(1, &node).await;
        Arc::new(node)
    }

    /// The only voter of a cluster whose security state was never seeded.
    async fn unseeded_leader() -> Arc<crate::council::CouncilNode> {
        let node = council_node().await;
        node.initialize(std::collections::BTreeMap::from([(
            1,
            crate::council::types::CouncilNodeInfo {
                addr: "127.0.0.1:9444".parse().unwrap(),
                name: "node-1".into(),
            },
        )]))
        .await
        .unwrap();
        crate::council::wait_until_leading(&node).await;
        // The no-op that opens the term, and the membership, are applied.
        node.write(crate::council::types::RaftRequest::Noop)
            .await
            .unwrap();
        node
    }

    /// The leader's view of a seeded cluster with `tokens`.
    fn leader_view(tokens: Vec<ApiToken>) -> crate::sesame::security_view::SecurityView {
        let (key, _) = crate::sesame::secret::generate_age_keypair(
            crate::sesame::types::AgeKeyScope::ClusterWide,
            &[7; 32],
            0,
        )
        .unwrap();
        crate::sesame::security_view::SecurityView {
            compatibility: crate::compatibility::CURRENT,
            security: crate::sesame::types::SecurityState {
                age_keypairs: vec![key],
                api_tokens: tokens,
                ..Default::default()
            },
            permissions: Default::default(),
            acme: None,
        }
    }

    fn user_token() -> ApiToken {
        create_token("u", ApiRole::ReadOnly, TokenScope::default(), None)
            .unwrap()
            .token
    }

    /// A node of a cluster with a master key, whose token list is empty.
    fn without_tokens(council: Arc<crate::council::CouncilNode>) -> AuthState {
        AuthState::new(new_token_store(), Some("rbrg_service".to_string())).with_council(council)
    }

    async fn refusal_text(state: AuthState) -> String {
        let response = respond(guarded_router(state), &[]).await;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(RefusalReason::is_refusal(&response), "it isn't audited");
        let body = axum::body::to_bytes(response.into_body(), 1024)
            .await
            .unwrap();
        String::from_utf8(body.to_vec()).unwrap()
    }

    /// #3490: an empty list on a node that hasn't heard from the council
    /// says nothing about the cluster.
    #[tokio::test]
    async fn a_node_that_does_not_know_the_tokens_yet_refuses_everybody_but_the_cluster() {
        let state = without_tokens(council_node().await);
        assert_eq!(refusal_text(state.clone()).await, NO_TOKENS_YET_MESSAGE);
        let as_cluster = status_of(guarded_router(state), Some("Bearer rbrg_service")).await;
        assert_eq!(as_cluster, StatusCode::OK);
    }

    #[tokio::test]
    async fn a_plaintext_node_without_a_seat_says_that_it_never_gets_the_tokens() {
        let state = without_tokens(council_node().await).on_plaintext_cluster(true);
        assert_eq!(refusal_text(state).await, NO_SEAT_NO_TOKENS_MESSAGE);
    }

    #[tokio::test]
    async fn a_node_whose_leader_has_no_tokens_stays_open() {
        let council = council_node().await;
        council
            .adopt_leader_security_view(leader_view(vec![]))
            .await;
        let status = status_of(guarded_router(without_tokens(council)), None).await;
        assert_eq!(status, StatusCode::OK);
    }

    /// The list follows the council's state a moment later.
    #[tokio::test]
    async fn a_node_whose_list_lags_behind_the_leaders_view_refuses() {
        let council = council_node().await;
        council
            .adopt_leader_security_view(leader_view(vec![user_token()]))
            .await;
        let text = refusal_text(without_tokens(council)).await;
        assert_eq!(text, NO_TOKENS_YET_MESSAGE);
    }

    /// A cluster with a master key and no bootstrap file has no security
    /// state until its first token. Its leader must let that one be made.
    #[tokio::test]
    async fn the_leader_of_an_unseeded_cluster_stays_open_until_the_first_token() {
        let council = unseeded_leader().await;
        assert!(!council.holds_security_state().await);
        let state = without_tokens(Arc::clone(&council)).on_plaintext_cluster(true);
        let open = status_of(guarded_router(state.clone()), None).await;
        assert_eq!(open, StatusCode::OK);

        council
            .write(crate::council::types::RaftRequest::CreateApiToken(
                user_token(),
            ))
            .await
            .unwrap();
        assert_eq!(refusal_text(state).await, NO_TOKENS_YET_MESSAGE);
    }

    /// Without a master key there is no service token, so the cluster's own
    /// calls arrive without one too: it stays open on purpose.
    #[tokio::test]
    async fn a_credential_free_development_cluster_stays_open() {
        let state = AuthState::new(new_token_store(), None).with_council(council_node().await);
        assert_eq!(status_of(guarded_router(state), None).await, StatusCode::OK);
    }

    #[tokio::test]
    async fn middleware_accepts_the_service_token_as_system() {
        // A non-empty user store, so the bootstrap bypass is off.
        let user = create_token("u", ApiRole::ReadOnly, TokenScope::default(), None).unwrap();
        let store = new_token_store();
        store.write().await.push(user.token);
        let state = AuthState::new(store, Some("rbrg_service".to_string()));
        let status = status_of(guarded_router(state), Some("Bearer rbrg_service")).await;
        assert_eq!(status, StatusCode::OK);
    }

    /// The appliance console's token (#2150) reads as a read-only,
    /// unscoped principal of its own, on every node that holds the service
    /// token it's derived from.
    #[tokio::test]
    async fn middleware_accepts_the_console_token_as_a_read_only_principal() {
        let user = create_token("u", ApiRole::ReadOnly, TokenScope::default(), None).unwrap();
        let store = new_token_store();
        store.write().await.push(user.token);
        let service = crate::sesame::token::derive_service_token(&[3u8; 32]).unwrap();
        let console = crate::sesame::token::derive_console_token(&service).unwrap();
        let state = AuthState::new(store, Some(service));
        let router = Router::new()
            .route(
                "/x",
                get(
                    |axum::Extension(ctx): axum::Extension<AuthContext>| async move {
                        format!("{} {:?} {:?}", ctx.token_name, ctx.role, ctx.scoped_apps)
                    },
                ),
            )
            .layer(from_fn_with_state(state, auth_middleware));
        let response = respond(router, &[("authorization", &format!("Bearer {console}"))]).await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 1024)
            .await
            .unwrap();
        assert_eq!(
            std::str::from_utf8(&body).unwrap(),
            format!("{CONSOLE_PRINCIPAL} ReadOnly None")
        );
    }

    #[tokio::test]
    async fn another_clusters_console_token_is_refused() {
        let user = create_token("u", ApiRole::ReadOnly, TokenScope::default(), None).unwrap();
        let store = new_token_store();
        store.write().await.push(user.token);
        let ours = crate::sesame::token::derive_service_token(&[3u8; 32]).unwrap();
        let theirs = crate::sesame::token::derive_service_token(&[4u8; 32]).unwrap();
        let console = crate::sesame::token::derive_console_token(&theirs).unwrap();
        let state = AuthState::new(store, Some(ours));
        let status = status_of(guarded_router(state), Some(&format!("Bearer {console}"))).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[test]
    fn the_console_principal_is_read_only_and_human() {
        let ctx = console_context();
        assert_eq!(ctx.role, ApiRole::ReadOnly);
        assert_eq!(ctx.granted_role, ApiRole::ReadOnly);
        assert!(require_role(&ctx, ApiRole::Deployer).is_err());
        assert_eq!(
            ctx.principal_kind(),
            crate::sesame::types::PrincipalKind::Human
        );
    }

    #[tokio::test]
    async fn middleware_rejects_an_unknown_bearer_once_a_user_token_exists() {
        let user = create_token("u", ApiRole::ReadOnly, TokenScope::default(), None).unwrap();
        let store = new_token_store();
        store.write().await.push(user.token);
        let state = AuthState::new(store, Some("rbrg_service".to_string()));
        let status = status_of(guarded_router(state), Some("Bearer rbrg_nope")).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    // --- AUTH1 scope enforcement ---

    fn scoped_ctx(apps: Option<Vec<&str>>, namespaces: Option<Vec<&str>>) -> AuthContext {
        AuthContext {
            token_name: "scoped".to_string(),
            principal_id: "token:scoped".to_string(),
            role: ApiRole::Deployer,
            kind: crate::sesame::types::TokenKind::Human,
            granted_role: ApiRole::Deployer,
            scoped_apps: apps.map(|a| a.into_iter().map(String::from).collect()),
            scoped_namespaces: namespaces.map(|n| n.into_iter().map(String::from).collect()),
        }
    }

    #[test]
    fn scoped_deployer_is_refused_outside_its_namespace() {
        let ctx = scoped_ctx(None, Some(vec!["a"]));
        let err = authorize_scoped(Some(&ctx), "web", "b").unwrap_err();
        assert_eq!(err.status(), StatusCode::FORBIDDEN);
    }

    #[test]
    fn scoped_deployer_is_allowed_inside_its_namespace() {
        let ctx = scoped_ctx(None, Some(vec!["a"]));
        assert!(authorize_scoped(Some(&ctx), "web", "a").is_ok());
    }

    #[test]
    fn scoped_deployer_is_refused_outside_its_apps() {
        let ctx = scoped_ctx(Some(vec!["web"]), None);
        let err = authorize_scoped(Some(&ctx), "api", "default").unwrap_err();
        assert_eq!(err.status(), StatusCode::FORBIDDEN);
    }

    #[test]
    fn unscoped_token_is_allowed_everywhere() {
        let ctx = scoped_ctx(None, None);
        assert!(authorize_scoped(Some(&ctx), "anything", "anywhere").is_ok());
    }

    #[test]
    fn pre_init_and_system_pass_the_scope_check() {
        assert!(authorize_scoped(None, "web", "a").is_ok());
        assert!(authorize_scoped(Some(&system_context()), "web", "a").is_ok());
    }

    // --- AUTH4 system principal restriction ---

    #[test]
    fn system_principal_is_refused_on_user_management_routes() {
        let err = authorize_user(Some(&system_context()), ApiRole::Admin).unwrap_err();
        assert_eq!(err.status(), StatusCode::FORBIDDEN);
    }

    #[test]
    fn real_admin_still_passes_user_management_routes() {
        let admin = AuthContext {
            token_name: "alice".to_string(),
            principal_id: "token:alice".to_string(),
            role: ApiRole::Admin,
            kind: crate::sesame::types::TokenKind::Human,
            granted_role: ApiRole::Admin,
            scoped_apps: None,
            scoped_namespaces: None,
        };
        assert!(authorize_user(Some(&admin), ApiRole::Admin).is_ok());
    }

    #[test]
    fn require_system_accepts_only_the_system_principal() {
        // The system principal passes.
        assert!(require_system(Some(&system_context())).is_ok());
        // A normal Admin user does not (it is not the internal principal).
        let admin = AuthContext {
            token_name: "alice".to_string(),
            principal_id: "token:alice".to_string(),
            role: ApiRole::Admin,
            kind: crate::sesame::types::TokenKind::Human,
            granted_role: ApiRole::Admin,
            scoped_apps: None,
            scoped_namespaces: None,
        };
        assert!(require_system(Some(&admin)).is_err());
        // The bootstrap window (no context) is refused too — internal
        // endpoints are never part of first-run setup.
        assert!(require_system(None).is_err());
    }

    /// The dashboard accepts the service token at `/ui/session`, and the
    /// session it makes carries the service principal's *name*. That cookie is
    /// read-only, so it must never pass a node-to-node gate: `require_system`
    /// once checked only the name, and a stolen cookie could run jobs.
    #[test]
    fn require_system_refuses_a_session_made_from_the_service_token() {
        let identity = super::super::session::SessionIdentity {
            token_name: SYSTEM_PRINCIPAL.to_string(),
            principal_id: SYSTEM_PRINCIPAL.to_string(),
            scope: TokenScope::default(),
        };
        let session = readonly_session_context(&identity);
        assert_eq!(session.token_name, SYSTEM_PRINCIPAL);
        assert!(require_system(Some(&session)).is_err());
        assert!(is_system_principal(&system_context()));
        assert!(!is_system_principal(&session));
    }

    #[tokio::test]
    async fn a_valid_bearer_authenticates_through_the_off_lock_path() {
        let user = create_token("u", ApiRole::Admin, TokenScope::default(), None).unwrap();
        let store = new_token_store();
        store.write().await.push(user.token);
        let state = AuthState::new(store, None);
        let header = format!("Bearer {}", user.plaintext);
        let status = status_of(guarded_router(state), Some(&header)).await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn a_revoked_bearer_is_refused_by_the_middleware() {
        let admin = create_token("admin", ApiRole::Admin, TokenScope::default(), None).unwrap();
        let user = create_token("u", ApiRole::ReadOnly, TokenScope::default(), None).unwrap();
        let store = new_token_store();
        store.write().await.push(admin.token);
        store.write().await.push(user.token);
        let state = AuthState::new(store.clone(), None);
        let header = format!("Bearer {}", user.plaintext);
        assert_eq!(
            status_of(guarded_router(state.clone()), Some(&header)).await,
            StatusCode::OK
        );

        store.write().await.retain(|token| token.name != "u");
        assert_eq!(
            status_of(guarded_router(state), Some(&header)).await,
            StatusCode::UNAUTHORIZED
        );
    }

    #[test]
    fn a_rotated_tokens_new_and_old_secrets_both_authenticate_with_the_fast_hash() {
        let created = create_token("ci", ApiRole::Deployer, TokenScope::default(), None).unwrap();
        let (new_secret, token) = rotate(&created, Duration::from_secs(3_600));
        // Both secrets are stored as 32-byte SHA-256 digests.
        assert_eq!(token.token_hash.len(), 32);
        assert_eq!(
            token.previous_secret.as_ref().map(|p| p.token_hash.len()),
            Some(32)
        );
        let tokens = vec![token];
        assert!(authenticate(&new_secret, &tokens).is_ok());
        assert!(authenticate(&created.plaintext, &tokens).is_ok());
    }

    #[tokio::test]
    async fn a_burst_of_invalid_bearers_does_not_hold_the_store_lock() {
        // The whole point of AUTH5: bad bearers must not serialise on the
        // store lock. We hammer the middleware with junk bearers while a
        // writer keeps grabbing the write lock; if the middleware held the
        // read lock for long, the writer would starve. Here it doesn't,
        // because the middleware clones out and verifies off-lock.
        let user = create_token("u", ApiRole::ReadOnly, TokenScope::default(), None).unwrap();
        let store = new_token_store();
        store.write().await.push(user.token);
        let state = AuthState::new(store.clone(), None);

        // A writer that must make progress even under the auth burst.
        let writer_store = store.clone();
        let writer = tokio::spawn(async move {
            for _ in 0..20 {
                let _guard = writer_store.write().await;
                tokio::task::yield_now().await;
            }
        });

        // A burst of malformed bearers. `looks_like_token` rejects these
        // before any hashing.
        let mut requests = Vec::new();
        for i in 0..32 {
            let router = guarded_router(state.clone());
            let header = format!("Bearer rbrg_not_a_real_token_{i}");
            requests.push(tokio::spawn(async move {
                status_of(router, Some(&header)).await
            }));
        }

        // The writer completing promptly is the assertion that it wasn't
        // starved behind the auth burst.
        let writer_done = tokio::time::timeout(std::time::Duration::from_secs(5), writer).await;
        assert!(writer_done.is_ok(), "writer starved by the auth burst");

        for req in requests {
            assert_eq!(req.await.unwrap(), StatusCode::UNAUTHORIZED);
        }
    }

    #[tokio::test]
    async fn a_valid_session_cookie_authenticates_when_a_token_exists() {
        let user = create_token("u", ApiRole::ReadOnly, TokenScope::default(), None).unwrap();
        let store = new_token_store();
        store.write().await.push(user.token);
        let state = AuthState::new(store.clone(), Some("rbrg_service".to_string()));
        let id = session_for(&state, &store, "u").await;

        let cookie = format!("rb_session={id}");
        let status = respond(guarded_router(state), &[("cookie", &cookie)])
            .await
            .status();
        assert_eq!(status, StatusCode::OK);
    }

    /// The Proposals page shows forms by the token's own role, read from the
    /// store at the time, never the session's read-only one.
    #[tokio::test]
    async fn a_session_reports_its_tokens_own_role_while_it_stands() {
        let scope = TokenScope {
            apps: None,
            namespaces: Some(vec!["shop".to_string()]),
        };
        let alice = create_token("alice", ApiRole::Deployer, scope, None).unwrap();
        let mut holmes = create_token("holmes", ApiRole::Deployer, TokenScope::default(), None)
            .unwrap()
            .token;
        holmes.kind = TokenKind::Agent;
        let alice_id = token_principal_id(&alice.token);
        let holmes_id = token_principal_id(&holmes);
        let mut tokens = vec![alice.token, holmes];

        let context = session_write_context(&alice_id, &tokens).unwrap();
        assert_eq!(context.role, ApiRole::Deployer);
        assert_eq!(context.kind, TokenKind::Human);
        assert_eq!(context.principal_id, alice_id);
        assert_eq!(context.scoped_namespaces, Some(vec!["shop".to_string()]));

        // An agent's session decides nothing: its effective role is read-only.
        let agent = session_write_context(&holmes_id, &tokens).unwrap();
        assert_eq!(agent.role, ApiRole::ReadOnly);
        assert_eq!(agent.kind, TokenKind::Agent);

        // Nor does the service token's, nor a token since revoked or expired.
        assert!(session_write_context(SYSTEM_PRINCIPAL, &tokens).is_none());
        tokens[0].expires_at =
            Some(std::time::SystemTime::now() - std::time::Duration::from_secs(1));
        assert!(session_write_context(&alice_id, &tokens).is_none());
        tokens.remove(0);
        assert!(session_write_context(&alice_id, &tokens).is_none());
    }

    #[tokio::test]
    async fn a_session_request_carries_its_csrf_token() {
        let user = create_token("u", ApiRole::Deployer, TokenScope::default(), None).unwrap();
        let store = new_token_store();
        store.write().await.push(user.token);
        let state = AuthState::new(store.clone(), None);
        let id = session_for(&state, &store, "u").await;
        let seen = std::sync::Arc::new(std::sync::Mutex::new(None));
        let record = seen.clone();
        let router = Router::new()
            .route(
                "/x",
                get(
                    move |session: Option<
                        axum::Extension<super::super::session::BrowserSession>,
                    >| async move {
                        *record.lock().unwrap() = session.map(|s| s.0.csrf_token.clone());
                        "ok"
                    },
                ),
            )
            .layer(from_fn_with_state(state, auth_middleware));
        let cookie = format!("rb_session={id}");
        let status = respond(router, &[("cookie", &cookie)]).await.status();
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            seen.lock().unwrap().clone(),
            Some(super::super::session::csrf_token_for(&id))
        );
    }

    /// Create a session for the stored token named `name`, the way the login
    /// handler does: keyed by the token's principal id, capped at its expiry.
    async fn session_for(state: &AuthState, store: &TokenStore, name: &str) -> String {
        let token = store
            .read()
            .await
            .iter()
            .find(|t| t.name == name)
            .cloned()
            .unwrap();
        let identity = super::super::session::SessionIdentity {
            token_name: token.name.clone(),
            principal_id: token_principal_id(&token),
            scope: token.scope.clone(),
        };
        state.sessions.create(identity, token.expires_at).await.id
    }

    async fn cookie_status(state: &AuthState, id: &str) -> StatusCode {
        let cookie = format!("rb_session={id}");
        respond(guarded_router(state.clone()), &[("cookie", &cookie)])
            .await
            .status()
    }

    #[tokio::test]
    async fn a_session_is_refused_once_its_token_is_revoked() {
        // Two tokens, so removing one doesn't reopen the bootstrap window.
        let user = create_token("u", ApiRole::ReadOnly, TokenScope::default(), None).unwrap();
        let other = create_token("other", ApiRole::Admin, TokenScope::default(), None).unwrap();
        let store = new_token_store();
        store.write().await.extend([user.token, other.token]);
        let state = AuthState::new(store.clone(), None);
        let id = session_for(&state, &store, "u").await;
        assert_eq!(cookie_status(&state, &id).await, StatusCode::OK);

        store.write().await.retain(|t| t.name != "u");
        assert_eq!(cookie_status(&state, &id).await, StatusCode::UNAUTHORIZED);
        // The dead session is dropped, not just skipped.
        assert!(state.sessions.validate(&id).await.is_none());
    }

    #[tokio::test]
    async fn a_session_is_refused_once_its_token_expires() {
        let user = create_token("u", ApiRole::ReadOnly, TokenScope::default(), None).unwrap();
        let store = new_token_store();
        store.write().await.push(user.token);
        let state = AuthState::new(store.clone(), None);
        let id = session_for(&state, &store, "u").await;
        assert_eq!(cookie_status(&state, &id).await, StatusCode::OK);

        // The token lapses after login; the session must not carry on.
        store.write().await[0].expires_at =
            Some(std::time::SystemTime::now() - std::time::Duration::from_secs(1));
        assert_eq!(cookie_status(&state, &id).await, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn a_same_name_reissue_does_not_revive_an_old_session() {
        let old = create_token("u", ApiRole::ReadOnly, TokenScope::default(), None).unwrap();
        let store = new_token_store();
        store.write().await.push(old.token);
        let state = AuthState::new(store.clone(), None);
        let id = session_for(&state, &store, "u").await;

        // Revoke `u` and issue a new token under the same name.
        let reissued = create_token("u", ApiRole::ReadOnly, TokenScope::default(), None).unwrap();
        *store.write().await = vec![reissued.token];
        assert_eq!(cookie_status(&state, &id).await, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn a_service_token_session_holds_while_the_service_token_is_configured() {
        let user = create_token("u", ApiRole::ReadOnly, TokenScope::default(), None).unwrap();
        let store = new_token_store();
        store.write().await.push(user.token);
        let identity = super::super::session::SessionIdentity {
            token_name: SYSTEM_PRINCIPAL.to_string(),
            principal_id: SYSTEM_PRINCIPAL.to_string(),
            scope: TokenScope::default(),
        };

        let with_service = AuthState::new(store.clone(), Some("rbrg_service".to_string()));
        let id = with_service
            .sessions
            .create(identity.clone(), None)
            .await
            .id;
        assert_eq!(cookie_status(&with_service, &id).await, StatusCode::OK);

        let without_service = AuthState::new(store, None);
        let id = without_service.sessions.create(identity, None).await.id;
        assert_eq!(
            cookie_status(&without_service, &id).await,
            StatusCode::UNAUTHORIZED
        );
    }

    #[test]
    fn a_stored_token_named_system_never_authenticates() {
        // Defence in depth (AUTH4): even if a token named `__system` reaches the
        // store through some future write path that skips `create_token`'s
        // guard, it must not authenticate as the system principal.
        let created = create_token("legit", ApiRole::Admin, TokenScope::default(), None).unwrap();
        let mut smuggled = created.token.clone();
        smuggled.name = SYSTEM_PRINCIPAL.to_string();
        let result = authenticate(&created.plaintext, &[smuggled]);
        assert!(result.is_err(), "a stored __system token authenticated");
    }

    fn mint_test_workload_jwt(
        app: &str,
        namespace: &str,
    ) -> (String, super::super::types::OidcSigningConfig) {
        mint_test_workload_jwt_for(app, namespace, &super::super::oidc::api_audience("test"))
    }

    fn mint_test_workload_jwt_for(
        app: &str,
        namespace: &str,
        audience: &str,
    ) -> (String, super::super::types::OidcSigningConfig) {
        let ikm = b"test-oidc-wrapping-material-32b!".to_vec();
        let config =
            super::super::oidc::generate_oidc_keypair("https://test.reliaburger.dev", &ikm)
                .unwrap();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let claims = super::super::types::WorkloadJwtClaims {
            iss: "https://test.reliaburger.dev".to_string(),
            sub: format!("spiffe://test/ns/{namespace}/app/{app}"),
            aud: vec![audience.to_string()],
            exp: now + 3600,
            iat: now,
            namespace: namespace.to_string(),
            app: app.to_string(),
            cluster: "test".to_string(),
            node: "node-01".to_string(),
            instance: format!("{app}-g1-0"),
        };
        let jwt = super::super::oidc::mint_jwt(&claims, &config, &ikm).unwrap();
        (jwt, config)
    }

    /// #709: a workload holding a JWT from before a signing-key rotation
    /// keeps authenticating once the verifier refreshes, and the new key's
    /// tokens authenticate beside it. Once the old key's window has passed,
    /// its tokens are refused.
    #[test]
    fn workload_jwt_keeps_working_across_a_signing_key_rotation() {
        let (old_jwt, old) = mint_test_workload_jwt("api", "team-a");
        let verifier = WorkloadJwtVerifier::new(old.clone(), "test");
        let ikm = b"test-oidc-wrapping-material-32b!".to_vec();
        let new = super::super::oidc::generate_oidc_keypair("https://test.reliaburger.dev", &ikm)
            .unwrap();
        let mut state = super::super::types::SecurityState {
            oidc_signing_config: Some(old),
            ..Default::default()
        };
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        super::super::oidc::rotate_signing_key(&mut state, new.clone(), now + 60, now).unwrap();

        verifier.refresh(&state, now);
        assert!(
            verifier.verify(&old_jwt).is_some(),
            "the old key's token stopped working"
        );
        let claims: super::super::types::WorkloadJwtClaims = {
            let (jwt, _) = mint_test_workload_jwt("api", "team-a");
            let parts: Vec<&str> = jwt.split('.').collect();
            serde_json::from_slice(
                &base64::Engine::decode(
                    &base64::engine::general_purpose::URL_SAFE_NO_PAD,
                    parts[1],
                )
                .unwrap(),
            )
            .unwrap()
        };
        let new_jwt = super::super::oidc::mint_jwt(&claims, &new, &ikm).unwrap();
        assert!(
            verifier.verify(&new_jwt).is_some(),
            "the new key's token didn't verify"
        );

        verifier.refresh(&state, now + 60);
        assert!(
            verifier.verify(&old_jwt).is_none(),
            "a retired key's token still verified"
        );
        assert!(verifier.verify(&new_jwt).is_some());
    }

    #[test]
    fn a_workload_jwt_verifies_to_a_scoped_read_only_context() {
        let (jwt, config) = mint_test_workload_jwt("api", "team-a");
        let verifier = WorkloadJwtVerifier::new(config, "test");

        let claims = verifier
            .verify(&jwt)
            .expect("valid workload JWT should verify");
        let ctx = workload_context(&claims);
        assert_eq!(ctx.role, ApiRole::ReadOnly);
        assert_eq!(ctx.scoped_apps.as_deref(), Some(&["api".to_string()][..]));
        assert_eq!(
            ctx.scoped_namespaces.as_deref(),
            Some(&["team-a".to_string()][..])
        );
        // Confined to its own app/namespace, refused on the cluster-wide path.
        assert!(authorize_scoped(Some(&ctx), "api", "team-a").is_ok());
        assert!(authorize_scoped(Some(&ctx), "api", "team-b").is_err());
        assert!(require_unscoped(Some(&ctx)).is_err());
    }

    /// The workload's `token` carries `spiffe://<cluster>`, the audience
    /// cloud federation and the workload's peers check. Whoever it is handed
    /// to could replay it to the API for its hour, so the API takes only the
    /// `api-token` audience.
    #[test]
    fn a_workload_jwt_for_federation_is_not_an_api_login() {
        let (jwt, config) = mint_test_workload_jwt_for("api", "team-a", "spiffe://test");
        let verifier = WorkloadJwtVerifier::new(config, "test");
        assert!(verifier.verify(&jwt).is_none());
    }

    #[test]
    fn a_workload_jwt_for_another_cluster_is_rejected() {
        let (jwt, config) = mint_test_workload_jwt("api", "team-a");
        // A verifier for a different trust domain expects a different audience.
        let verifier = WorkloadJwtVerifier::new(config, "other-cluster");
        assert!(verifier.verify(&jwt).is_none());
    }

    #[test]
    fn looks_like_jwt_distinguishes_jwts_from_bearer_tokens() {
        assert!(looks_like_jwt("aaa.bbb.ccc"));
        assert!(!looks_like_jwt("rbrg_deadbeef"));
        assert!(!looks_like_jwt("aaa.bbb"));
        assert!(!looks_like_jwt("aaa..ccc"));
        assert!(!looks_like_jwt("aaa.bbb.ccc.ddd"));
    }

    #[test]
    fn authorize_permission_enforces_specs_only_for_principals_that_have_one() {
        use crate::config::{PermissionAction, PermissionSpec};
        let ctx = AuthContext {
            token_name: "ci".to_string(),
            principal_id: "token:ci".to_string(),
            role: ApiRole::Deployer,
            kind: crate::sesame::types::TokenKind::Human,
            granted_role: ApiRole::Deployer,
            scoped_apps: None,
            scoped_namespaces: None,
        };
        let mut permissions = std::collections::BTreeMap::new();

        // No spec for this principal → governed by role/scope alone (allow).
        assert!(
            authorize_permission(
                Some(&ctx),
                PermissionAction::Deploy,
                "web",
                "prod",
                &permissions
            )
            .is_ok()
        );

        // A spec that grants deploy on web/prod but nothing else.
        permissions.insert(
            "ci".to_string(),
            PermissionSpec {
                actions: vec!["deploy".to_string()],
                apps: vec!["web".to_string()],
                namespaces: Some(vec!["prod".to_string()]),
            },
        );
        assert!(
            authorize_permission(
                Some(&ctx),
                PermissionAction::Deploy,
                "web",
                "prod",
                &permissions
            )
            .is_ok()
        );
        // Wrong action / app / namespace are refused.
        assert!(
            authorize_permission(
                Some(&ctx),
                PermissionAction::Exec,
                "web",
                "prod",
                &permissions
            )
            .is_err()
        );
        assert!(
            authorize_permission(
                Some(&ctx),
                PermissionAction::Deploy,
                "api",
                "prod",
                &permissions
            )
            .is_err()
        );

        // Pre-init (None) and the system principal are never gated.
        assert!(
            authorize_permission(None, PermissionAction::Exec, "web", "prod", &permissions).is_ok()
        );
        let system = system_context();
        assert!(
            authorize_permission(
                Some(&system),
                PermissionAction::Exec,
                "web",
                "prod",
                &permissions
            )
            .is_ok()
        );
    }

    #[test]
    fn authorize_cluster_permission_needs_a_grant_for_every_app() {
        use crate::config::{PermissionAction, PermissionSpec};
        let ctx = AuthContext {
            token_name: "ops".to_string(),
            principal_id: "token:ops".to_string(),
            role: ApiRole::Admin,
            kind: crate::sesame::types::TokenKind::Human,
            granted_role: ApiRole::Admin,
            scoped_apps: None,
            scoped_namespaces: None,
        };
        let mut permissions = std::collections::BTreeMap::new();
        // No spec: role and scope alone decide.
        assert!(
            authorize_cluster_permission(Some(&ctx), PermissionAction::Admin, &permissions).is_ok()
        );

        permissions.insert(
            "ops".to_string(),
            PermissionSpec {
                actions: vec!["logs".to_string()],
                apps: vec!["web".to_string()],
                namespaces: None,
            },
        );
        // Logs on one app doesn't cover the whole cluster, and never admin.
        assert!(
            authorize_cluster_permission(Some(&ctx), PermissionAction::Logs, &permissions).is_err()
        );
        assert!(
            authorize_cluster_permission(Some(&ctx), PermissionAction::Admin, &permissions)
                .is_err()
        );

        permissions.get_mut("ops").unwrap().apps = vec!["*".to_string()];
        assert!(
            authorize_cluster_permission(Some(&ctx), PermissionAction::Logs, &permissions).is_ok()
        );

        // Pre-init and the system principal are never gated.
        assert!(authorize_cluster_permission(None, PermissionAction::Admin, &permissions).is_ok());
        assert!(
            authorize_cluster_permission(
                Some(&system_context()),
                PermissionAction::Admin,
                &permissions
            )
            .is_ok()
        );
    }

    #[test]
    fn a_session_context_inherits_the_token_scope() {
        // A tenant-scoped token that exchanges itself for a session cookie must
        // stay confined — its session context carries the same scope (C3).
        let identity = super::super::session::SessionIdentity {
            token_name: "scoped".to_string(),
            principal_id: "token:scoped".to_string(),
            scope: TokenScope {
                apps: Some(vec!["web".to_string()]),
                namespaces: Some(vec!["team-a".to_string()]),
            },
        };
        let ctx = readonly_session_context(&identity);
        assert_eq!(ctx.role, ApiRole::ReadOnly);
        assert_eq!(ctx.scoped_apps.as_deref(), Some(&["web".to_string()][..]));
        assert_eq!(
            ctx.scoped_namespaces.as_deref(),
            Some(&["team-a".to_string()][..])
        );
        // The scoped session is refused by the cluster-wide endpoints it must
        // not reach, and confined on the per-app ones.
        assert!(require_unscoped(Some(&ctx)).is_err());
        assert!(authorize_scoped(Some(&ctx), "web", "team-a").is_ok());
        assert!(authorize_scoped(Some(&ctx), "web", "team-b").is_err());
    }

    #[tokio::test]
    async fn an_unknown_session_cookie_is_rejected() {
        let user = create_token("u", ApiRole::ReadOnly, TokenScope::default(), None).unwrap();
        let store = new_token_store();
        store.write().await.push(user.token);
        let state = AuthState::new(store, Some("rbrg_service".to_string()));

        let status = respond(guarded_router(state), &[("cookie", "rb_session=deadbeef")])
            .await
            .status();
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn an_unauthenticated_html_request_redirects_to_login() {
        let user = create_token("u", ApiRole::ReadOnly, TokenScope::default(), None).unwrap();
        let store = new_token_store();
        store.write().await.push(user.token);
        let state = AuthState::new(store, Some("rbrg_service".to_string()));

        let resp = respond(guarded_router(state), &[("accept", "text/html")]).await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        assert_eq!(resp.headers().get("location").unwrap(), "/ui/login");
    }

    #[test]
    fn bearer_get_sets_authorization_when_token_present() {
        let client = reqwest::Client::new();
        let req = bearer_get(&client, "http://x/v1/status", Some("rbrg_abc"))
            .build()
            .unwrap();
        assert_eq!(
            req.headers().get("authorization").unwrap(),
            "Bearer rbrg_abc"
        );
    }

    #[test]
    fn bearer_get_omits_authorization_when_token_absent() {
        let client = reqwest::Client::new();
        let req = bearer_get(&client, "http://x/v1/status", None)
            .build()
            .unwrap();
        assert!(req.headers().get("authorization").is_none());
    }
}
