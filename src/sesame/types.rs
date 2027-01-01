//! Data types for the Sesame security subsystem.
//!
//! All persistent security state — CAs, node certificates, API tokens,
//! age keypairs, join tokens — is defined here. These types are stored
//! in Raft (via serde) and referenced throughout the codebase.

use std::fmt;
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

// ---------------------------------------------------------------------------
// Serial numbers
// ---------------------------------------------------------------------------

/// A certificate serial number. Monotonically increasing, assigned by the CA.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SerialNumber(pub u64);

impl fmt::Display for SerialNumber {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "0x{:02x}", self.0)
    }
}

// ---------------------------------------------------------------------------
// CA hierarchy
// ---------------------------------------------------------------------------

/// Which CA in the hierarchy this represents.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CaRole {
    Root,
    Node,
    Workload,
    Ingress,
}

impl fmt::Display for CaRole {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CaRole::Root => write!(f, "Root"),
            CaRole::Node => write!(f, "Node"),
            CaRole::Workload => write!(f, "Workload"),
            CaRole::Ingress => write!(f, "Ingress"),
        }
    }
}

/// A private key encrypted with an HKDF-derived wrapping key (AES-256-GCM).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WrappedKey {
    /// AES-256-GCM ciphertext of the private key DER.
    pub ciphertext: Vec<u8>,
    /// 96-bit nonce for AES-256-GCM.
    pub nonce: [u8; 12],
    /// HKDF salt (random, stored alongside ciphertext).
    pub hkdf_salt: [u8; 32],
    /// HKDF info string identifying the purpose of this key.
    pub hkdf_info: String,
}

/// Where a CA stands in a rotation (F04 R1).
///
/// Outside a rotation every CA is `Active`. Beginning a rotation adds the new
/// CA as `Active` and marks the one it replaces `Retiring`: verifiers still
/// trust it, but nothing new is signed with it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum CaState {
    /// Signs new certificates and is trusted by every verifier.
    Active,
    /// Trusted, never used to sign, and due to go once the rotation is
    /// finalised.
    Retiring {
        /// When the longest-lived leaf this CA could have signed before the
        /// rotation began expires. After it nothing can depend on the CA, so
        /// finalise no longer has to prove that leaves moved.
        until: SystemTime,
    },
}

/// One CA in the hierarchy (root, node, workload, or ingress).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CertificateAuthority {
    /// Which CA this is.
    pub role: CaRole,
    /// DER-encoded X.509 certificate.
    pub certificate_der: Vec<u8>,
    /// DER-encoded private key, encrypted with HKDF-derived wrapping key.
    /// None for the root CA on cluster nodes (root key is deleted after init).
    pub private_key_wrapped: Option<WrappedKey>,
    /// Serial number of this CA certificate.
    pub serial: SerialNumber,
    /// When this CA certificate was issued.
    pub not_before: SystemTime,
    /// When this CA certificate expires.
    pub not_after: SystemTime,
    /// The parent CA's serial (None for the root CA).
    pub issuer_serial: Option<SerialNumber>,
    /// Generation counter: 0 at init, one more for each rotation of the
    /// role (`RaftRequest::CaRotationBegin`).
    pub generation: u64,
    /// Whether this CA signs, or is only trusted while a rotation finishes.
    pub state: CaState,
}

/// The node leaf the council last issued to a node, kept so finalising a Node
/// CA rotation can tell whether any node still depends on the retiring CA.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NodeLeafRecord {
    /// The serial allocated for the leaf.
    pub serial: SerialNumber,
    /// The generation of the Node CA that was active when the serial was
    /// allocated, which is the CA that signs it. An allocation isn't proof
    /// the node installed the leaf: see `installed_generation`.
    pub ca_generation: u64,
    /// The newest Node CA generation the node has acknowledged trusting
    /// (F04 R4). A node acknowledges once it has installed the council's
    /// trust set, so a Node CA rotation re-issues leaves only after every
    /// node will accept them, and finalises only after that too.
    pub trust_generation: u64,
    /// The newest Node CA generation the node has proven it holds a leaf
    /// from, by authenticating a trust acknowledgement with that leaf
    /// (#2720). Finalising a Node CA rotation counts this, not
    /// `ca_generation`, because a renewal whose answer was lost leaves the
    /// node holding only its old leaf.
    pub installed_generation: u64,
}

/// An intermediate CA the council has made a key for and is waiting for the
/// operator to sign (F04 R4).
///
/// `relish ca rotate` asks for it, signs the CSR with the root key it holds
/// locally and sends the certificate back. The private key never leaves the
/// cluster and the root key never reaches it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PendingIntermediate {
    /// Which intermediate this replaces.
    pub role: CaRole,
    /// The generation the new CA will have: the active one's plus one.
    pub generation: u64,
    /// The serial the certificate must carry, allocated by the council so it
    /// never collides with a revoked one.
    pub serial: SerialNumber,
    /// The PKCS#10 request for the new key, DER.
    pub csr_der: Vec<u8>,
    /// The new private key, wrapped with the cluster's wrapping key.
    pub private_key_wrapped: WrappedKey,
}

// ---------------------------------------------------------------------------
// Node certificate
// ---------------------------------------------------------------------------

/// A certificate issued to a cluster node for inter-node mTLS.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NodeCertificate {
    /// The node's unique identifier (used as CN in the certificate).
    pub node_id: String,
    /// DER-encoded X.509 certificate, signed by the Node CA.
    pub certificate_der: Vec<u8>,
    /// DER-encoded private key (stored on the node, not in Raft).
    #[serde(skip)]
    pub private_key_der: Vec<u8>,
    /// Serial number assigned by the Node CA.
    pub serial: SerialNumber,
    /// Certificate validity start.
    pub not_before: SystemTime,
    /// Certificate validity end (default: 1 year from issuance).
    pub not_after: SystemTime,
    /// The Node CA generation that signed this certificate.
    pub ca_generation: u64,
}

// ---------------------------------------------------------------------------
// SPIFFE identity
// ---------------------------------------------------------------------------

/// A SPIFFE URI identifying a workload.
/// Format: `spiffe://CLUSTER/ns/NAMESPACE/app/APP_NAME`
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SpiffeUri {
    /// The trust domain (cluster name).
    pub trust_domain: String,
    /// The namespace containing the workload.
    pub namespace: String,
    /// The workload type (app or job).
    pub workload_type: WorkloadType,
    /// The workload name.
    pub name: String,
}

impl SpiffeUri {
    /// Renders the full URI string.
    pub fn to_uri(&self) -> String {
        let kind = match self.workload_type {
            WorkloadType::App => "app",
            WorkloadType::Job => "job",
        };
        format!(
            "spiffe://{}/ns/{}/{}/{}",
            self.trust_domain, self.namespace, kind, self.name
        )
    }
}

impl fmt::Display for SpiffeUri {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.to_uri())
    }
}

/// Whether the workload is a long-running app or a batch job.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum WorkloadType {
    App,
    Job,
}

// ---------------------------------------------------------------------------
// Workload identity
// ---------------------------------------------------------------------------

/// The full identity bundle for a running workload instance.
///
/// Lives in worker memory and on the workload's tmpfs mount — never
/// serialised to Raft. The private key must not leave the worker node.
#[derive(Debug, Clone)]
pub struct WorkloadIdentity {
    /// The SPIFFE URI for this workload.
    pub spiffe_uri: SpiffeUri,
    /// DER-encoded X.509 certificate, signed by the Workload CA.
    pub certificate_der: Vec<u8>,
    /// DER-encoded private key (generated per-instance, never leaves tmpfs).
    pub private_key_der: Vec<u8>,
    /// PEM-encoded CA trust chain (Workload CA cert + Root CA cert).
    pub ca_chain_pem: String,
    /// OIDC JWT token, signed by the cluster's Ed25519 OIDC signing key,
    /// with the `spiffe://<cluster>` audience: the token a workload hands
    /// to cloud federation and its peers. Written as `token`.
    pub jwt_token: String,
    /// The same workload's JWT with the audience only the cluster API
    /// accepts ([`crate::sesame::oidc::api_audience`]). Written as
    /// `api-token`.
    pub api_jwt_token: String,
    /// When this identity was issued.
    pub issued_at: SystemTime,
    /// When the certificate expires (default: 1 hour from issuance).
    pub expires_at: SystemTime,
    /// When the next rotation should occur (default: 30 min from issuance).
    pub next_rotation: SystemTime,
    /// Whether this certificate is operating under a grace period extension.
    pub grace_extended: bool,
}

// ---------------------------------------------------------------------------
// OIDC signing configuration
// ---------------------------------------------------------------------------

/// OIDC signing configuration for workload identity JWTs.
///
/// Stored in Raft as part of `SecurityState`. The Ed25519 private key
/// is wrapped with the same HKDF mechanism used for CA private keys.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OidcSigningConfig {
    /// Ed25519 private key for signing JWTs, wrapped with AES-256-GCM.
    pub signing_key_wrapped: WrappedKey,
    /// Ed25519 public key bytes (published via JWKS endpoint).
    pub public_key_der: Vec<u8>,
    /// Key ID for the JWKS entry.
    pub key_id: String,
    /// The issuer URL (e.g., "<https://prod.reliaburger.dev>").
    pub issuer: String,
}

/// A replaced OIDC signing key that still verifies (#709).
///
/// `relish identity rotate-signing-key` moves the active key here and signs
/// with a new one. Workloads hold JWTs from the old key for up to their
/// lifetime, so the old public key stays in JWKS and keeps verifying until
/// `not_after`. Its private key is dropped: it never signs again.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RetiringOidcKey {
    /// Ed25519 public key bytes.
    pub public_key_der: Vec<u8>,
    /// The `kid` its tokens declare.
    pub key_id: String,
    /// Unix seconds after which tokens signed with it are refused.
    pub not_after: u64,
}

/// Claims embedded in a workload identity JWT.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct WorkloadJwtClaims {
    /// Issuer: the cluster's OIDC endpoint URL.
    pub iss: String,
    /// Subject: the workload's SPIFFE URI.
    pub sub: String,
    /// Audience: always includes "spiffe://CLUSTER", plus any per-app audiences.
    pub aud: Vec<String>,
    /// Expiration time (Unix timestamp).
    pub exp: u64,
    /// Issued-at time (Unix timestamp).
    pub iat: u64,
    /// Workload namespace.
    #[serde(rename = "reliaburger.dev/namespace")]
    pub namespace: String,
    /// Workload app or job name.
    #[serde(rename = "reliaburger.dev/app")]
    pub app: String,
    /// Cluster name (trust domain).
    #[serde(rename = "reliaburger.dev/cluster")]
    pub cluster: String,
    /// Node ID where the workload runs.
    #[serde(rename = "reliaburger.dev/node")]
    pub node: String,
    /// Instance ID within the app.
    #[serde(rename = "reliaburger.dev/instance")]
    pub instance: String,
}

// ---------------------------------------------------------------------------
// API tokens
// ---------------------------------------------------------------------------

/// Whose token it is: a person's, or an agent's (#1682).
///
/// An agent token authenticates with the read-only role on every route
/// except the proposal and lease routes, which read its granted role, so
/// it can propose a change but never make one. "Human" describes the
/// token, not who's typing: an agent using a person's token is that
/// person, as far as the cluster can tell.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TokenKind {
    /// A person's token, and every token made without `--agent`.
    #[default]
    Human,
    /// An agent's token, made with `relish token create --agent`.
    Agent,
}

impl TokenKind {
    /// `human` or `agent`, as audit records and listings spell it.
    pub fn as_str(self) -> &'static str {
        match self {
            TokenKind::Human => "human",
            TokenKind::Agent => "agent",
        }
    }
}

/// What kind of principal an audit record names (#1682's design), so
/// `relish audit --principal-kind agent` lists everything agents did.
///
/// It comes from what the API knows about the caller, never from a name:
/// a token's [`TokenKind`], the node's own service principal, or a
/// workload's verified identity. Like the token kind, it's a label for the
/// audit, not a security boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrincipalKind {
    /// A person's token, a browser session, or a node with no tokens yet.
    Human,
    /// An agent's token.
    Agent,
    /// A workload's identity token.
    Workload,
    /// The cluster itself: the nodes' service principal, and background
    /// work such as expiry and sweeps.
    System,
    /// A guardrail policy that approved a proposal.
    Policy,
    /// No valid credential, or a summary of many callers.
    Unknown,
}

impl PrincipalKind {
    /// Every kind, in the order `relish audit --help` lists them.
    pub const ALL: [PrincipalKind; 6] = [
        PrincipalKind::Human,
        PrincipalKind::Agent,
        PrincipalKind::Workload,
        PrincipalKind::System,
        PrincipalKind::Policy,
        PrincipalKind::Unknown,
    ];

    /// The kind as audit records spell it.
    pub fn as_str(self) -> &'static str {
        match self {
            PrincipalKind::Human => "human",
            PrincipalKind::Agent => "agent",
            PrincipalKind::Workload => "workload",
            PrincipalKind::System => "system",
            PrincipalKind::Policy => "policy",
            PrincipalKind::Unknown => "unknown",
        }
    }
}

impl From<TokenKind> for PrincipalKind {
    fn from(kind: TokenKind) -> Self {
        match kind {
            TokenKind::Human => PrincipalKind::Human,
            TokenKind::Agent => PrincipalKind::Agent,
        }
    }
}

impl std::str::FromStr for PrincipalKind {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        PrincipalKind::ALL
            .into_iter()
            .find(|kind| kind.as_str() == value)
            .ok_or_else(|| {
                let names: Vec<&str> = PrincipalKind::ALL
                    .iter()
                    .map(|kind| kind.as_str())
                    .collect();
                format!(
                    "unknown principal kind {value:?}: use one of {}",
                    names.join(", ")
                )
            })
    }
}

/// The role granted to an API token.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ApiRole {
    /// Full access: deploy, stop, create tokens, manage secrets.
    Admin,
    /// Deploy and stop apps, view status.
    Deployer,
    /// View status, logs, resolve only.
    ReadOnly,
}

impl fmt::Display for ApiRole {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ApiRole::Admin => write!(f, "admin"),
            ApiRole::Deployer => write!(f, "deployer"),
            ApiRole::ReadOnly => write!(f, "read-only"),
        }
    }
}

/// Scope restrictions on an API token.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct TokenScope {
    /// If set, token can only act on these app names.
    pub apps: Option<Vec<String>>,
    /// If set, token can only act within these namespaces.
    pub namespaces: Option<Vec<String>>,
}

impl TokenScope {
    /// Returns true if this scope allows the given app in the given namespace.
    pub fn allows(&self, app: &str, namespace: &str) -> bool {
        let app_ok = self
            .apps
            .as_ref()
            .is_none_or(|apps| apps.iter().any(|a| a == app));
        let ns_ok = self
            .namespaces
            .as_ref()
            .is_none_or(|nss| nss.iter().any(|n| n == namespace));
        app_ok && ns_ok
    }
}

/// An API token for human or CI access to the cluster.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApiToken {
    /// Human-readable name for the token.
    pub name: String,
    /// SHA-256 digest of the full token secret (see `sesame::token::hash_secret`).
    pub token_hash: Vec<u8>,
    /// The role granted to this token.
    pub role: ApiRole,
    /// A person's token or an agent's (#1682).
    #[serde(default)]
    pub kind: TokenKind,
    /// Optional scope restrictions.
    pub scope: TokenScope,
    /// When the token expires.
    pub expires_at: Option<SystemTime>,
    /// When the token's current secret was issued: at creation, then at
    /// each `relish token rotate`.
    pub created_at: SystemTime,
    /// The secret this token had before its last rotation, while it is
    /// still accepted. `None` when the token was never rotated, or was
    /// rotated with no grace period.
    #[serde(default)]
    pub previous_secret: Option<PreviousSecret>,
    /// An agent token's grant to inject and clear workload faults in its
    /// namespaces (#2845), made with `relish token create --agent --faults`.
    /// `None` for every other token.
    #[serde(default)]
    pub fault_grant: Option<FaultGrant>,
}

/// What an agent token's fault grant records: the person who made it, so
/// every fault the agent injects names them in the audit log (#2845).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FaultGrant {
    /// The minting token's name.
    pub sponsor: String,
    /// The minting credential's principal id (`token:<digest>`).
    pub sponsor_principal: String,
}

/// A rotated-out token secret that keeps working until `valid_until`, so
/// clients can move to the new secret without an outage (F05 I3).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PreviousSecret {
    /// SHA-256 digest of the old secret.
    pub token_hash: Vec<u8>,
    /// When the old secret stops working.
    pub valid_until: SystemTime,
}

/// A new secret for an existing API token, as `RaftRequest::RotateApiToken`
/// carries it. The leader hashes the secret and reads the clock, so every
/// replica applies the same values.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TokenRotation {
    /// The token being rotated.
    pub name: String,
    /// SHA-256 digest of the new secret.
    pub token_hash: Vec<u8>,
    /// When the new secret was issued.
    pub rotated_at: SystemTime,
    /// When the new secret expires.
    pub expires_at: Option<SystemTime>,
    /// Until when the old secret keeps working; `None` ends it at once.
    pub previous_valid_until: Option<SystemTime>,
}

// ---------------------------------------------------------------------------
// Age keypair (secret encryption)
// ---------------------------------------------------------------------------

/// The scope of an age keypair.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum AgeKeyScope {
    /// Cluster-wide default keypair.
    ClusterWide,
    /// Namespace-scoped keypair.
    Namespace(String),
}

/// The `code` of the 503 the public-key route answers while the leader
/// hasn't created an opted-in namespace's key yet (#3389). `relish secret
/// pubkey` waits on this code, and on no other 503.
pub const SECRET_KEY_NOT_READY: &str = "secret_key_not_ready";

/// The `code` of the 503 the public-key route answers when it needs the
/// leader and can't reach one, as during an election (#3389). `relish
/// secret pubkey` waits on it like [`SECRET_KEY_NOT_READY`].
pub const LEADER_UNAVAILABLE: &str = "leader_unavailable";

/// Public recipient and generation for encrypting new cluster secrets.
///
/// This response deliberately contains no wrapped or plaintext private key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecretPublicKey {
    /// age X25519 recipient string.
    pub public_key: String,
    /// Generation selected from the node's applied cluster state.
    pub generation: u64,
}

/// An age keypair used for encrypting/decrypting secrets.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgeKeypair {
    /// The scope of this keypair.
    pub scope: AgeKeyScope,
    /// The age public key (safe to distribute).
    pub public_key: String,
    /// The age private key, wrapped with HKDF-derived key.
    pub private_key_wrapped: WrappedKey,
    /// Generation counter, incremented on `relish secret rotate`.
    pub generation: u64,
    /// Whether this key is read-only (old generation, kept for decryption
    /// of not-yet-re-encrypted secrets during rotation).
    pub read_only: bool,
}

/// Which age key generation sealed one stored secret (PKI8).
///
/// Age ciphertext doesn't disclose its recipient, so the only reliable
/// moment to note which generation sealed a stored `ENC[AGE:...]` value
/// is when the value is written: new config values are encrypted against
/// the scope's *active* public key, so applying an app spec records the
/// active generation for each of its encrypted values. Finalising a
/// rotation checks these records — a secret still sealed under an older
/// generation blocks retirement of the key that can decrypt it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SecretSeal {
    /// The scope whose key sealed the value.
    pub scope: AgeKeyScope,
    /// The generation of that scope's key at write time.
    pub generation: u64,
}

/// One stored secret that a namespace's first key re-sealed (F05 I4).
///
/// When a namespace opts in to its own key, the leader decrypts each of the
/// namespace's `ENC[AGE:...]` values with the cluster-wide key and seals
/// the same plaintext again with the new namespace key. The new key and
/// every re-sealed value commit in one Raft entry, so no replica ever sees
/// the key without the values it can open.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResealedSecret {
    /// The app whose environment holds the value.
    pub app_id: crate::meat::types::AppId,
    /// The environment variable's name.
    pub env_key: String,
    /// The `ENC[AGE:...]` value the leader read. If the stored value has
    /// changed since, the whole entry is refused.
    pub previous: String,
    /// The same plaintext sealed under the namespace's key.
    pub sealed: String,
}

// ---------------------------------------------------------------------------
// Join token
// ---------------------------------------------------------------------------

/// Node attestation mode required for joining.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AttestationMode {
    /// No additional attestation beyond the join token.
    None,
    /// Require TPM 2.0 attestation quote during join.
    Tpm,
    /// Require a pre-issued client certificate from an external CA.
    Certificate,
}

/// A one-time-use join token for adding a node to the cluster.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JoinToken {
    /// SHA-256 hash of the token value (plaintext is never stored).
    pub token_hash: [u8; 32],
    /// When the token expires (default: 15 minutes from creation).
    pub expires_at: SystemTime,
    /// Whether the token has been consumed.
    pub consumed: bool,
    /// Node attestation mode required for this token.
    pub attestation_mode: AttestationMode,
    /// The node id this token may enrol (PKI4/M4). A join request must carry
    /// exactly this id, and the issued cert's SPIFFE SAN is built from it, so a
    /// token minted for `node-05` cannot be used to obtain a `node-01`
    /// certificate.
    pub node_id: String,
}

// ---------------------------------------------------------------------------
// Certificate revocation list
// ---------------------------------------------------------------------------

/// The cluster's certificate revocation list, distributed via gossip.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Crl {
    /// Permanent identity retirements, retained across certificate rotation.
    pub retired_nodes:
        std::collections::BTreeMap<String, crate::cluster::retirement::NodeRetirement>,
    /// Revoked certificate entries.
    pub entries: Vec<CrlEntry>,
    /// Monotonically increasing version, incremented on every update.
    pub version: u64,
    /// When this CRL was last updated.
    pub updated_at: SystemTime,
}

impl Default for Crl {
    fn default() -> Self {
        Self {
            retired_nodes: Default::default(),
            entries: Vec::new(),
            version: 0,
            updated_at: SystemTime::UNIX_EPOCH,
        }
    }
}

/// A single revoked certificate.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CrlEntry {
    /// Serial number of the revoked certificate.
    pub serial: SerialNumber,
    /// Which CA issued the revoked certificate.
    pub issuer: CaRole,
    /// When the certificate was revoked.
    pub revoked_at: SystemTime,
    /// Human-readable reason (e.g. "node-07 compromised").
    pub reason: String,
    /// When the revoked certificate would have expired on its own.
    ///
    /// Once it has, the entry is dead weight: an expired certificate fails
    /// validation whether or not it appears on a revocation list. Carrying it
    /// forever is how a long-lived cluster's CRL — replicated in every Raft
    /// snapshot and re-read on every TLS handshake — grows without bound (O5).
    ///
    /// `None` when the caller doesn't know the certificate's validity; those
    /// entries are never pruned, which is the safe direction to be wrong.
    pub expires_at: Option<SystemTime>,
}

// ---------------------------------------------------------------------------
// Cluster security state
// ---------------------------------------------------------------------------

/// Serials the council hands out stay below this. Recovery identities take
/// theirs at random from `[ORDINARY_SERIAL_LIMIT, 2^63)` (#3308), and the CRL
/// entry that records one's use is keyed by that serial alone, so an
/// ordinary certificate must never be given one there. The counter starts
/// near 1 and moves by one per certificate, so it would take 2^62
/// certificates to get here; the check is for a corrupted or hand-edited
/// state.
pub const ORDINARY_SERIAL_LIMIT: u64 = 1 << 62;

/// The counter reached [`ORDINARY_SERIAL_LIMIT`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("the council has handed out every certificate serial below 2^62")]
pub struct SerialSpaceExhausted;

/// The full security state stored in Raft.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct SecurityState {
    /// The CA hierarchy (root + intermediates).
    pub certificate_authorities: Vec<CertificateAuthority>,
    /// Age keypairs for secret encryption.
    pub age_keypairs: Vec<AgeKeypair>,
    /// API tokens (hashed).
    pub api_tokens: Vec<ApiToken>,
    /// Outstanding join tokens.
    pub join_tokens: Vec<JoinToken>,
    /// Next serial number to assign.
    pub next_serial: u64,
    /// OIDC signing configuration for workload identity JWTs.
    pub oidc_signing_config: Option<OidcSigningConfig>,
    /// Signing keys a rotation replaced, still verifying until their
    /// `not_after` (#709).
    pub retiring_oidc_keys: Vec<RetiringOidcKey>,
    /// Certificate revocation list.
    pub crl: Crl,
    /// Sealing generation per stored encrypted secret, keyed by
    /// `namespace/app/ENV_KEY` (PKI8). An encrypted secret with no entry
    /// counts as "unknown generation" and blocks finalise until re-encrypted.
    pub secret_seals: std::collections::BTreeMap<String, SecretSeal>,
    /// The latest node leaf issued to each node, keyed by node id (F04 R1).
    pub node_leaves: std::collections::BTreeMap<String, NodeLeafRecord>,
    /// Intermediates waiting for the operator's signature, at most one per
    /// role (F04 R4).
    pub pending_intermediates: Vec<PendingIntermediate>,
}

impl SecurityState {
    /// Whether this state was seeded: it holds a CA, a secret key or a token.
    /// The council refuses to seed an initialised state again.
    pub fn is_initialised(&self) -> bool {
        !self.certificate_authorities.is_empty()
            || !self.age_keypairs.is_empty()
            || !self.api_tokens.is_empty()
    }

    /// The CA that signs new certificates for a role: the newest `Active`
    /// one. `None` when the state holds no CA for the role.
    pub fn active_ca(&self, role: CaRole) -> Option<&CertificateAuthority> {
        self.certificate_authorities
            .iter()
            .filter(|ca| ca.role == role && ca.state == CaState::Active)
            .max_by_key(|ca| ca.generation)
    }

    /// Every CA a verifier should accept for a role, the active one first and
    /// then any that are retiring. Outside a rotation that's one CA.
    pub fn trusted_cas(&self, role: CaRole) -> Vec<&CertificateAuthority> {
        let mut cas: Vec<&CertificateAuthority> = self
            .certificate_authorities
            .iter()
            .filter(|ca| ca.role == role)
            .collect();
        // `false` sorts before `true`, so the active CA leads, then the
        // retiring ones newest first.
        cas.sort_by_key(|ca| {
            (
                ca.state != CaState::Active,
                std::cmp::Reverse(ca.generation),
            )
        });
        cas
    }

    /// What a node outside the council needs from this state to do its own
    /// job (#1477), for the leader to serve it. It keeps what verifies (CA
    /// certificates, token hashes, the CRL, node leaf records), the wrapped
    /// age keys that decrypt the secrets of apps the node runs, and the
    /// wrapped Ingress CA key that signs its ingress leaves. Every wrapped key
    /// opens only with the master key, which every node already holds.
    ///
    /// It drops what issues identity: the root, Node and Workload CA keys, the
    /// OIDC signing key, join tokens, secret seals, pending intermediates and
    /// the serial counter.
    pub fn node_view(&self) -> SecurityState {
        let certificate_authorities = self
            .certificate_authorities
            .iter()
            .map(|ca| CertificateAuthority {
                private_key_wrapped: ca
                    .private_key_wrapped
                    .clone()
                    .filter(|_| ca.role == CaRole::Ingress),
                ..ca.clone()
            })
            .collect();
        SecurityState {
            certificate_authorities,
            age_keypairs: self.age_keypairs.clone(),
            api_tokens: self.api_tokens.clone(),
            crl: self.crl.clone(),
            node_leaves: self.node_leaves.clone(),
            ..SecurityState::default()
        }
    }

    /// The CA a role is rotating away from, if a rotation is in progress.
    pub fn retiring_ca(&self, role: CaRole) -> Option<&CertificateAuthority> {
        self.certificate_authorities
            .iter()
            .find(|ca| ca.role == role && matches!(ca.state, CaState::Retiring { .. }))
    }

    /// The **active** keypair for a scope — the one new secrets should be
    /// encrypted with. That is the highest-generation key that is *not*
    /// read-only. During a rotation the vector holds the retiring key (marked
    /// read-only) plus the new one, so a plain `.find()` returns the retiring
    /// key and encrypts under the key that is about to be deleted (PKI8). Only
    /// if every key for the scope is read-only (a scope mid-retirement with no
    /// replacement) does this fall back to the newest of those, so it never
    /// returns nothing when a key exists.
    pub fn active_age_keypair(&self, scope: &AgeKeyScope) -> Option<&AgeKeypair> {
        self.age_keypairs
            .iter()
            .filter(|kp| &kp.scope == scope && !kp.read_only)
            .max_by_key(|kp| kp.generation)
            .or_else(|| {
                self.age_keypairs
                    .iter()
                    .filter(|kp| &kp.scope == scope)
                    .max_by_key(|kp| kp.generation)
            })
    }

    /// Every keypair for a scope, newest generation first — the set to try
    /// when *decrypting*, so a secret encrypted under any still-present
    /// generation (active or retiring) can be read during a rotation window.
    pub fn age_keypairs_for_scope(&self, scope: &AgeKeyScope) -> Vec<&AgeKeypair> {
        let mut kps: Vec<&AgeKeypair> = self
            .age_keypairs
            .iter()
            .filter(|kp| &kp.scope == scope)
            .collect();
        kps.sort_by_key(|kp| std::cmp::Reverse(kp.generation));
        kps
    }

    /// Whether `namespace` has a secret key of its own (F05 I4).
    pub fn has_namespace_key(&self, namespace: &str) -> bool {
        let scope = AgeKeyScope::Namespace(namespace.to_string());
        self.age_keypairs.iter().any(|kp| kp.scope == scope)
    }

    /// Every keypair that may decrypt a value stored in `namespace`, newest
    /// generation first.
    ///
    /// A namespace with a key of its own gets only its own keys: no
    /// fallback to the cluster-wide key, or a value sealed for the whole
    /// cluster would still open there and the boundary would be nominal
    /// (F05 I4). A namespace without one uses the cluster-wide keys.
    pub fn decryption_keypairs(&self, namespace: &str) -> Vec<&AgeKeypair> {
        if self.has_namespace_key(namespace) {
            self.age_keypairs_for_scope(&AgeKeyScope::Namespace(namespace.to_string()))
        } else {
            self.age_keypairs_for_scope(&AgeKeyScope::ClusterWide)
        }
    }

    /// The active cluster-wide age keypair (for encrypting new secrets).
    pub fn cluster_age_keypair(&self) -> Option<&AgeKeypair> {
        self.active_age_keypair(&AgeKeyScope::ClusterWide)
    }

    /// The active namespace-scoped age keypair (for encrypting new secrets).
    pub fn namespace_age_keypair(&self, namespace: &str) -> Option<&AgeKeypair> {
        self.active_age_keypair(&AgeKeyScope::Namespace(namespace.to_string()))
    }

    /// Allocate the next serial number, refusing one at or above
    /// [`ORDINARY_SERIAL_LIMIT`].
    pub fn next_serial(&mut self) -> Result<SerialNumber, SerialSpaceExhausted> {
        if self.next_serial >= ORDINARY_SERIAL_LIMIT {
            return Err(SerialSpaceExhausted);
        }
        let serial = SerialNumber(self.next_serial);
        self.next_serial += 1;
        Ok(serial)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #1477: the view a node outside the council gets holds nothing that
    /// issues identity: no CA key but the Ingress CA's, no OIDC signing key,
    /// no join tokens, seals or pending intermediates.
    #[test]
    fn a_node_view_keeps_what_verifies_and_drops_what_issues() {
        let init = crate::sesame::init::initialize_cluster("view", "node-1").unwrap();
        let mut state = init.security_state;
        state.join_tokens.push(JoinToken {
            token_hash: [7; 32],
            expires_at: std::time::SystemTime::now(),
            consumed: false,
            attestation_mode: AttestationMode::None,
            node_id: "node-2".into(),
        });
        assert!(state.oidc_signing_config.is_some());
        assert!(
            state
                .certificate_authorities
                .iter()
                .any(|ca| ca.role != CaRole::Ingress && ca.private_key_wrapped.is_some()),
            "the fixture should hold an issuing key to drop"
        );

        let view = state.node_view();

        for (kept, original) in view
            .certificate_authorities
            .iter()
            .zip(&state.certificate_authorities)
        {
            let expected =
                original.role == CaRole::Ingress && original.private_key_wrapped.is_some();
            assert_eq!(
                kept.private_key_wrapped.is_some(),
                expected,
                "{:?}",
                original.role
            );
            assert_eq!(kept.certificate_der, original.certificate_der);
        }
        assert_eq!(
            view.certificate_authorities.len(),
            state.certificate_authorities.len()
        );
        assert!(view.oidc_signing_config.is_none());
        assert!(view.join_tokens.is_empty());
        assert!(view.secret_seals.is_empty());
        assert!(view.pending_intermediates.is_empty());
        assert_eq!(view.next_serial, 0);
        assert_eq!(view.api_tokens, state.api_tokens);
        assert_eq!(view.age_keypairs, state.age_keypairs);
        assert_eq!(view.crl, state.crl);
        assert!(view.is_initialised());
    }

    #[test]
    fn serial_number_display_hex() {
        assert_eq!(SerialNumber(1).to_string(), "0x01");
        assert_eq!(SerialNumber(255).to_string(), "0xff");
        assert_eq!(SerialNumber(4096).to_string(), "0x1000");
    }

    #[test]
    fn ca_role_display() {
        assert_eq!(CaRole::Root.to_string(), "Root");
        assert_eq!(CaRole::Node.to_string(), "Node");
    }

    #[test]
    fn spiffe_uri_format() {
        let uri = SpiffeUri {
            trust_domain: "prod".to_string(),
            namespace: "default".to_string(),
            workload_type: WorkloadType::App,
            name: "api".to_string(),
        };
        assert_eq!(uri.to_uri(), "spiffe://prod/ns/default/app/api");
    }

    #[test]
    fn spiffe_uri_job_format() {
        let uri = SpiffeUri {
            trust_domain: "staging".to_string(),
            namespace: "batch".to_string(),
            workload_type: WorkloadType::Job,
            name: "migrate".to_string(),
        };
        assert_eq!(uri.to_uri(), "spiffe://staging/ns/batch/job/migrate");
    }

    #[test]
    fn token_scope_allows_unrestricted() {
        let scope = TokenScope::default();
        assert!(scope.allows("any-app", "any-namespace"));
    }

    fn age_kp(scope: AgeKeyScope, generation: u64, read_only: bool) -> AgeKeypair {
        AgeKeypair {
            scope,
            public_key: format!("pub-{generation}"),
            private_key_wrapped: WrappedKey {
                ciphertext: Vec::new(),
                nonce: [0u8; 12],
                hkdf_salt: [0u8; 32],
                hkdf_info: "test".to_string(),
            },
            generation,
            read_only,
        }
    }

    #[test]
    fn active_age_keypair_prefers_the_newest_non_read_only_key() {
        // Mid-rotation: gen 0 is read-only (retiring), gen 1 is the new active
        // key. Encryption must pick gen 1, not the first-in-vec gen 0 (PKI8).
        let state = SecurityState {
            age_keypairs: vec![
                age_kp(AgeKeyScope::ClusterWide, 0, true),
                age_kp(AgeKeyScope::ClusterWide, 1, false),
            ],
            ..SecurityState::default()
        };
        assert_eq!(state.cluster_age_keypair().unwrap().generation, 1);
    }

    #[test]
    fn age_keypairs_for_scope_are_newest_first() {
        let state = SecurityState {
            age_keypairs: vec![
                age_kp(AgeKeyScope::ClusterWide, 0, true),
                age_kp(AgeKeyScope::ClusterWide, 2, false),
                age_kp(AgeKeyScope::Namespace("other".into()), 5, false),
                age_kp(AgeKeyScope::ClusterWide, 1, true),
            ],
            ..SecurityState::default()
        };
        let gens: Vec<u64> = state
            .age_keypairs_for_scope(&AgeKeyScope::ClusterWide)
            .iter()
            .map(|kp| kp.generation)
            .collect();
        assert_eq!(
            gens,
            vec![2, 1, 0],
            "decryption tries newest generation first"
        );
    }

    #[test]
    fn a_namespace_without_its_own_key_decrypts_with_the_cluster_keys() {
        let state = SecurityState {
            age_keypairs: vec![
                age_kp(AgeKeyScope::ClusterWide, 0, true),
                age_kp(AgeKeyScope::ClusterWide, 1, false),
                age_kp(AgeKeyScope::Namespace("team-a".into()), 0, false),
            ],
            ..SecurityState::default()
        };
        assert!(!state.has_namespace_key("team-b"));
        let scopes: Vec<(AgeKeyScope, u64)> = state
            .decryption_keypairs("team-b")
            .iter()
            .map(|kp| (kp.scope.clone(), kp.generation))
            .collect();
        assert_eq!(
            scopes,
            [(AgeKeyScope::ClusterWide, 1), (AgeKeyScope::ClusterWide, 0)],
            "team-a's key never opens team-b's values"
        );
    }

    #[test]
    fn a_namespace_with_its_own_key_never_falls_back_to_the_cluster_key() {
        let team_a = AgeKeyScope::Namespace("team-a".into());
        let state = SecurityState {
            age_keypairs: vec![
                age_kp(AgeKeyScope::ClusterWide, 0, false),
                age_kp(team_a.clone(), 0, true),
                age_kp(team_a.clone(), 1, false),
            ],
            ..SecurityState::default()
        };
        assert!(state.has_namespace_key("team-a"));
        let scopes: Vec<(AgeKeyScope, u64)> = state
            .decryption_keypairs("team-a")
            .iter()
            .map(|kp| (kp.scope.clone(), kp.generation))
            .collect();
        assert_eq!(scopes, [(team_a.clone(), 1), (team_a, 0)]);
    }

    #[test]
    fn token_scope_restricts_by_app() {
        let scope = TokenScope {
            apps: Some(vec!["api".to_string(), "web".to_string()]),
            namespaces: None,
        };
        assert!(scope.allows("api", "production"));
        assert!(!scope.allows("database", "production"));
    }

    #[test]
    fn token_scope_restricts_by_namespace() {
        let scope = TokenScope {
            apps: None,
            namespaces: Some(vec!["production".to_string()]),
        };
        assert!(scope.allows("api", "production"));
        assert!(!scope.allows("api", "staging"));
    }

    #[test]
    fn security_state_next_serial_increments() {
        let mut state = SecurityState::default();
        assert_eq!(state.next_serial(), Ok(SerialNumber(0)));
        assert_eq!(state.next_serial(), Ok(SerialNumber(1)));
        assert_eq!(state.next_serial(), Ok(SerialNumber(2)));
    }

    #[test]
    fn next_serial_stops_below_the_recovery_serial_range() {
        let mut state = SecurityState {
            next_serial: ORDINARY_SERIAL_LIMIT - 1,
            ..SecurityState::default()
        };
        assert_eq!(
            state.next_serial(),
            Ok(SerialNumber(ORDINARY_SERIAL_LIMIT - 1))
        );
        assert_eq!(state.next_serial(), Err(SerialSpaceExhausted));
        assert_eq!(state.next_serial, ORDINARY_SERIAL_LIMIT);
    }

    #[test]
    fn jwt_claims_serde_custom_field_names() {
        let claims = WorkloadJwtClaims {
            iss: "https://prod.reliaburger.dev".to_string(),
            sub: "spiffe://prod/ns/default/app/api".to_string(),
            aud: vec!["spiffe://prod".to_string()],
            exp: 1700000000,
            iat: 1699996400,
            namespace: "default".to_string(),
            app: "api".to_string(),
            cluster: "prod".to_string(),
            node: "node-01".to_string(),
            instance: "api-g1234-0".to_string(),
        };
        let json = serde_json::to_string(&claims).unwrap();
        assert!(json.contains("\"reliaburger.dev/namespace\":\"default\""));
        assert!(json.contains("\"reliaburger.dev/app\":\"api\""));
        assert!(json.contains("\"reliaburger.dev/cluster\":\"prod\""));
        assert!(json.contains("\"reliaburger.dev/node\":\"node-01\""));
        assert!(json.contains("\"reliaburger.dev/instance\":\"api-g1234-0\""));

        // Round-trip
        let decoded: WorkloadJwtClaims = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, claims);
    }

    #[test]
    fn security_state_default_has_no_oidc_config() {
        let state = SecurityState::default();
        assert!(state.oidc_signing_config.is_none());
    }
}
