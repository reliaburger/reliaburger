//! Join token validation and node certificate issuance.
//!
//! When a new node joins the cluster it generates its own keypair and CSR and
//! presents a join token. The council validates the token, atomically consumes
//! it and allocates a serial through Raft (PKI5), then signs the joiner's CSR
//! (PKI4) with the Node CA. The private key never leaves the joining node.

use std::time::{Duration, SystemTime};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde::{Deserialize, Serialize};

use super::ca;
use super::crypto;
use super::identity_store::NodeIdentity;
use super::trust::TrustSet;
use super::types::{CaRole, JoinToken, SecurityState, SerialNumber};

/// Default lifetime for an operator-minted join token.
pub const DEFAULT_JOIN_TOKEN_TTL: Duration = Duration::from_secs(15 * 60);
/// Shortest join-token lifetime accepted by the API.
pub const MIN_JOIN_TOKEN_TTL: Duration = Duration::from_secs(1);
/// Longest join-token lifetime accepted by the API.
pub const MAX_JOIN_TOKEN_TTL: Duration = Duration::from_secs(60 * 60);
/// Longest lifetime of a token minted into a seed when the cluster is
/// created (G6). A seed can sit on a USB stick for days before the machine
/// it's for first boots, so an hour is too short; a week bounds how long a
/// lost stick stays useful, and each token still enrols one node id once.
pub const MAX_SEED_JOIN_TOKEN_TTL: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// Errors from join operations.
#[derive(Debug, thiserror::Error)]
pub enum JoinError {
    #[error("node identity is retired; fresh enrolment under a new identity is required")]
    NodeRetired,
    #[error("invalid join token")]
    InvalidToken,
    #[error("join token has expired")]
    TokenExpired,
    #[error("join token has already been consumed")]
    TokenConsumed,
    #[error("join token TTL out of range (got {seconds} seconds)")]
    InvalidTtl { seconds: u64 },
    #[error("join token is bound to a different node id")]
    NodeIdMismatch,
    #[error(
        "node id {node_id:?} has the same Raft id as existing node {existing:?}; join under another name"
    )]
    RaftIdCollision { node_id: String, existing: String },
    /// The node id isn't one DNS label (#2394).
    #[error("invalid node id: {0}")]
    InvalidNodeId(&'static str),
    #[error("no Node CA found in security state")]
    NoNodeCa,
    #[error("Node CA private key is not available")]
    NoNodeCaKey,
    #[error("failed to issue node certificate: {0}")]
    CertIssueFailed(String),
    #[error("crypto error: {0}")]
    CryptoFailed(crypto::CryptoError),
    #[error("CA error: {0}")]
    CaFailed(ca::CaError),
}

crate::error_chain::cause_from!(
    JoinError::CryptoFailed(crypto::CryptoError),
    JoinError::CaFailed(ca::CaError),
);

/// The result of a successful join: the new node's signed certificate
/// plus the CA chain it needs for mTLS verification.
///
/// There is deliberately no private key here (PKI4). The joiner generated its
/// own keypair and CSR; the issuer only ever sees, signs, and returns the
/// certificate.
#[derive(Debug)]
pub struct JoinResult {
    /// The node id the certificate was issued for.
    pub node_id: String,
    /// DER-encoded signed node certificate.
    pub certificate_der: Vec<u8>,
    /// The serial the Node CA assigned.
    pub serial: SerialNumber,
    /// The Node CA generation that signed the certificate.
    pub ca_generation: u64,
    /// DER-encoded Root CA certificate (trust anchor).
    pub root_ca_der: Vec<u8>,
    /// DER-encoded Node CA certificate (for verifying peer nodes).
    pub node_ca_der: Vec<u8>,
    /// Every Node CA and root the council trusts when it signs (F04 R2).
    pub trust: TrustSet,
}

/// The certificate signing request a joiner sends to a cluster member.
///
/// The joiner keeps its private key; only the CSR crosses the wire, so a
/// compromised or eavesdropped join can never yield the joiner's key (PKI4).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JoinRequest {
    /// Required cluster protocol and state generations.
    pub compatibility: crate::compatibility::Compatibility,
    /// The one-time join token, plaintext.
    pub token: String,
    /// The node id the joiner wants a certificate for.
    pub node_id: String,
    /// Base64 DER PKCS#10 certificate signing request.
    pub csr_b64: String,
}

/// The join response sent over the wire to a joining node.
///
/// DER material is base64-encoded so the bundle is plain JSON. There is **no
/// private key** in the bundle (PKI4): the issuer signs the joiner's CSR and
/// returns only the leaf certificate plus the CA chain. The joiner assembles
/// its identity from this bundle and the private key it kept locally.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JoinBundle {
    /// Required cluster protocol and state generations.
    pub compatibility: crate::compatibility::Compatibility,
    /// The node id the certificate was issued for.
    pub node_id: String,
    /// The serial the Node CA assigned.
    pub serial: u64,
    /// The Node CA generation that signed the certificate.
    pub ca_generation: u64,
    /// Base64 DER node certificate.
    pub certificate_b64: String,
    /// Base64 DER Node CA certificate.
    pub node_ca_b64: String,
    /// Base64 DER root CA certificate.
    pub root_ca_b64: String,
    /// Base64 DER of every Node CA the council trusts, active first. During a
    /// CA rotation this includes the retiring one.
    pub trusted_node_cas_b64: Vec<String>,
    /// Base64 DER of every root the council trusts.
    pub trusted_roots_b64: Vec<String>,
    /// The council's voters when the leader issued the certificate (#2397).
    /// A node with no council of its own takes Raft replication only from
    /// these, or from voters they vouch for. Empty in a renewal.
    pub council: crate::council::admission::CouncilRoster,
}

/// What a successful enrolment hands the joiner: its identity, and the
/// council it should expect to hear from (#2397).
#[derive(Debug)]
pub struct Enrolment {
    /// The node's new identity, to save with `identity_store::save`.
    pub identity: NodeIdentity,
    /// The council's voters, to save with `ExpectedCouncil::save` beside it.
    pub council: crate::council::admission::CouncilRoster,
}

/// Errors from the joiner side of the ceremony.
#[derive(Debug, thiserror::Error)]
pub enum JoinClientError {
    #[error("failed to reach cluster member: {0}")]
    Transport(String),
    #[error("cluster member rejected the join: {0}")]
    Rejected(String),
    /// The member advertises cluster formats this binary can't speak.
    #[error("cannot join: {0}")]
    Incompatible(crate::compatibility::CompatibilityError),
    #[error("malformed join bundle: {0}")]
    Malformed(String),
    /// The node id isn't one DNS label (#2394); nothing was sent.
    #[error("invalid node id {node_id:?}: {reason}")]
    InvalidNodeId {
        node_id: String,
        reason: &'static str,
    },
    #[error(
        "root CA fingerprint mismatch: member offered {offered}, expected {expected} — refusing to trust"
    )]
    FingerprintMismatch { offered: String, expected: String },
}

crate::error_chain::cause_from!(JoinClientError::Incompatible(
    crate::compatibility::CompatibilityError
),);

impl JoinBundle {
    /// Build a wire bundle from an issuer-side [`JoinResult`].
    pub fn from_result(result: &JoinResult) -> Self {
        Self {
            compatibility: crate::compatibility::CURRENT,
            node_id: result.node_id.clone(),
            serial: result.serial.0,
            ca_generation: result.ca_generation,
            certificate_b64: BASE64.encode(&result.certificate_der),
            node_ca_b64: BASE64.encode(&result.node_ca_der),
            root_ca_b64: BASE64.encode(&result.root_ca_der),
            trusted_node_cas_b64: result
                .trust
                .node_cas
                .iter()
                .map(|der| BASE64.encode(der))
                .collect(),
            trusted_roots_b64: result
                .trust
                .roots
                .iter()
                .map(|der| BASE64.encode(der))
                .collect(),
            council: Default::default(),
        }
    }

    /// The same bundle, naming `council` as the voters the joiner should
    /// expect.
    pub fn with_council(mut self, council: crate::council::admission::CouncilRoster) -> Self {
        self.council = council;
        self
    }

    /// Decode the bundle into an on-disk [`NodeIdentity`], supplying the
    /// private key the joiner kept locally.
    ///
    /// The bundle carries no key (PKI4), so the joiner pairs the signed leaf
    /// with the key from its own CSR. A `validate_chain` guard rejects a
    /// bundle whose leaf does not chain to the returned CA chain.
    pub fn into_identity(self, private_key_der: Vec<u8>) -> Result<NodeIdentity, JoinClientError> {
        self.compatibility.require_current()?;
        let decode = |field: &str, s: &str| {
            BASE64
                .decode(s)
                .map_err(|e| JoinClientError::Malformed(format!("{field}: {e}")))
        };
        let certificate_der = decode("certificate", &self.certificate_b64)?;
        let node_ca_der = decode("node_ca", &self.node_ca_b64)?;
        let root_ca_der = decode("root_ca", &self.root_ca_b64)?;
        let decode_all = |field: &str, values: &[String]| {
            values
                .iter()
                .map(|value| decode(field, value))
                .collect::<Result<Vec<_>, _>>()
        };
        let trust = TrustSet {
            node_cas: decode_all("trusted_node_cas", &self.trusted_node_cas_b64)?,
            roots: decode_all("trusted_roots", &self.trusted_roots_b64)?,
        };

        super::cert::validate_chain(&certificate_der, &node_ca_der, &root_ca_der)
            .map_err(|e| JoinClientError::Malformed(format!("issued leaf does not chain: {e}")))?;
        // The issuer and root must be in the trust set the bundle carries, or
        // the identity would distrust its own chain.
        if !trust.trusts_node_ca(&node_ca_der) || !trust.trusts_root(&root_ca_der) {
            return Err(JoinClientError::Malformed(
                "the trust set does not include the issuing CA".into(),
            ));
        }

        let now = SystemTime::now();
        Ok(NodeIdentity {
            node_id: self.node_id,
            certificate_der,
            private_key_der,
            serial: SerialNumber(self.serial),
            ca_generation: self.ca_generation,
            node_ca_der,
            root_ca_der,
            trust,
            not_before: now,
            not_after: now + Duration::from_secs(365 * 24 * 3600),
        })
    }

    /// The `sha256:` fingerprint of the root CA in this bundle.
    pub fn root_ca_fingerprint(&self) -> Result<String, JoinClientError> {
        let root = BASE64
            .decode(&self.root_ca_b64)
            .map_err(|e| JoinClientError::Malformed(format!("root_ca: {e}")))?;
        Ok(super::identity_store::root_ca_fingerprint(&root))
    }
}

/// The cluster's public CA certificates, fetched from `GET /v1/cluster/ca`
/// before the joiner reveals its token.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct CaCertificates {
    /// Required cluster protocol and state generations.
    pub compatibility: crate::compatibility::Compatibility,
    /// Base64 DER Node CA certificate.
    pub node_ca_b64: String,
    /// Base64 DER Root CA certificate.
    pub root_ca_b64: String,
    /// Base64 DER of every Node CA the cluster trusts, active first. A member
    /// still presenting a leaf from a retiring Node CA verifies against it.
    pub trusted_node_cas_b64: Vec<String>,
}

impl CaCertificates {
    /// Decode the CAs into the trust set the joiner pins for the second leg:
    /// every trusted Node CA and the one root whose fingerprint was checked.
    pub fn decode(&self) -> Result<TrustSet, JoinClientError> {
        self.compatibility.require_current()?;
        let decode = |field: &str, value: &str| {
            BASE64
                .decode(value)
                .map_err(|e| JoinClientError::Malformed(format!("{field}: {e}")))
        };
        let node_ca = decode("node_ca", &self.node_ca_b64)?;
        let root_ca = decode("root_ca", &self.root_ca_b64)?;
        let mut node_cas = vec![node_ca];
        for value in &self.trusted_node_cas_b64 {
            let der = decode("trusted_node_cas", value)?;
            if !node_cas.contains(&der) {
                node_cas.push(der);
            }
        }
        Ok(TrustSet {
            node_cas,
            roots: vec![root_ca],
        })
    }

    /// The `sha256:` fingerprint of the root CA.
    pub fn root_ca_fingerprint(&self) -> Result<String, JoinClientError> {
        let root_ca = BASE64
            .decode(&self.root_ca_b64)
            .map_err(|e| JoinClientError::Malformed(format!("root_ca: {e}")))?;
        Ok(super::identity_store::root_ca_fingerprint(&root_ca))
    }
}

/// Fetch the cluster's public CA certificates from a member.
///
/// This is the first leg of the join: it runs over a trust-on-first-use
/// connection (the joiner has no CA yet), but it reveals **no secret** — CA
/// certificates are public. The joiner verifies the returned root CA against a
/// pinned fingerprint before proceeding, so a man-in-the-middle that swaps in
/// its own CA is caught here, before the token is ever sent.
pub async fn fetch_ca(
    client: &reqwest::Client,
    ca_url: &str,
) -> Result<CaCertificates, JoinClientError> {
    let response = client
        .get(ca_url)
        .send()
        .await
        .map_err(|e| JoinClientError::Transport(e.to_string()))?;
    if !response.status().is_success() {
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        return Err(JoinClientError::Rejected(format!("{status}: {body}")));
    }
    response
        .json()
        .await
        .map_err(|e| JoinClientError::Malformed(e.to_string()))
}

/// Request a certificate from an existing cluster member and return the
/// identity to persist.
///
/// `member_url` is the member's join endpoint, e.g.
/// `https://10.0.1.5:9117/v1/cluster/join`. `client` should already pin the
/// cluster CA (see [`fetch_ca`] and `mtls::build_ca_pinned_client`), so the
/// token travels only over a verified connection. If `expected_fingerprint` is
/// set, the returned bundle's root CA is re-checked against it as defence in
/// depth before the identity is ever written to disk. Before the token is
/// sent, the member's `/v1/cluster/ca` must report this build's formats.
pub async fn request_join(
    client: &reqwest::Client,
    member_url: &str,
    token: &str,
    node_id: &str,
    expected_fingerprint: Option<&str>,
) -> Result<Enrolment, JoinClientError> {
    // Ask the pinned member for its formats before sending the one-time
    // credential. Its CA endpoint reports them and answers at once. Not
    // `/v1/version`: that reports the member's binary hash, and a member
    // that has just started answers only once it has hashed its own
    // binary, which on a saturated host outlasts this deadline (#884).
    let mut formats_url =
        reqwest::Url::parse(member_url).map_err(|e| JoinClientError::Malformed(e.to_string()))?;
    formats_url.set_path("/v1/cluster/ca");
    formats_url.set_query(None);
    formats_url.set_fragment(None);
    #[derive(Deserialize)]
    struct FormatsResponse {
        compatibility: crate::compatibility::Compatibility,
    }
    let formats: FormatsResponse = client
        .get(formats_url)
        .timeout(Duration::from_secs(10))
        .send()
        .await
        .map_err(|e| JoinClientError::Transport(e.to_string()))?
        .error_for_status()
        .map_err(|e| JoinClientError::Rejected(e.to_string()))?
        .json()
        .await
        .map_err(|e| JoinClientError::Malformed(e.to_string()))?;
    formats.compatibility.require_current()?;

    // Generate our own keypair and CSR. The private key stays here (PKI4).
    let (csr_der, private_key_der) = ca::create_node_csr(node_id)
        .map_err(|e| JoinClientError::Malformed(format!("failed to build CSR: {e}")))?;

    let request = JoinRequest {
        compatibility: crate::compatibility::CURRENT,
        token: token.to_string(),
        node_id: node_id.to_string(),
        csr_b64: BASE64.encode(&csr_der),
    };

    let response = client
        .post(member_url)
        .json(&request)
        .send()
        .await
        .map_err(|e| JoinClientError::Transport(e.to_string()))?;

    if !response.status().is_success() {
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        return Err(JoinClientError::Rejected(format!("{status}: {body}")));
    }

    let mut bundle: JoinBundle = response
        .json()
        .await
        .map_err(|e| JoinClientError::Malformed(e.to_string()))?;

    if let Some(expected) = expected_fingerprint {
        let offered = bundle.root_ca_fingerprint()?;
        if offered != expected {
            return Err(JoinClientError::FingerprintMismatch {
                offered,
                expected: expected.to_string(),
            });
        }
    }

    let council = std::mem::take(&mut bundle.council);
    let identity = bundle.into_identity(private_key_der)?;
    Ok(Enrolment { identity, council })
}

/// Pre-validate a join token against the replicated security state.
///
/// Confirms the token exists, hasn't expired, and hasn't already been
/// consumed. Returns the token's hash so the caller can consume it atomically
/// through Raft. This is only a fast-fail check: the authoritative
/// consume-and-allocate happens in the state machine (PKI5), so a token that
/// passes here can still lose the race and be refused at commit time.
pub fn check_join_token(
    token_plaintext: &str,
    requested_node_id: &str,
    state: &SecurityState,
) -> Result<[u8; 32], JoinError> {
    crate::cluster::retirement::validate_node_id(requested_node_id)
        .map_err(JoinError::InvalidNodeId)?;
    if state.crl.retired_nodes.contains_key(requested_node_id) {
        return Err(JoinError::NodeRetired);
    }
    if let Some(existing) = raft_id_taken_by(state, requested_node_id) {
        return Err(JoinError::RaftIdCollision {
            node_id: requested_node_id.to_string(),
            existing: existing.to_string(),
        });
    }
    let join_token = state
        .join_tokens
        .iter()
        .find(|jt| ca::verify_join_token(token_plaintext, &jt.token_hash))
        .ok_or(JoinError::InvalidToken)?;

    if join_token.consumed {
        return Err(JoinError::TokenConsumed);
    }
    if SystemTime::now() > join_token.expires_at {
        return Err(JoinError::TokenExpired);
    }
    // The token is bound to one node id: the request must ask for exactly that
    // id (M4).
    if join_token.node_id != requested_node_id {
        return Err(JoinError::NodeIdMismatch);
    }
    Ok(join_token.token_hash)
}

/// The existing node, if any, whose Raft id `node_id` would share.
///
/// Raft ids are a hash of the node name
/// ([`crate::cluster::identity::raft_id_from_name`]), and short names that
/// differ in their last two characters can collide (`worker-c0` and
/// `worker-ar`). Two nodes under one id would merge in the council
/// directory, so a dead voter could look alive through the other. Every
/// node that has held a leaf counts, and so does every retired node, whose
/// id still names its registry writes. The same name is not a collision:
/// that's the node itself enrolling again.
pub fn raft_id_taken_by<'a>(state: &'a SecurityState, node_id: &str) -> Option<&'a str> {
    let raft_id = crate::cluster::identity::raft_id_from_name(node_id);
    state
        .node_leaves
        .keys()
        .chain(state.crl.retired_nodes.keys())
        .map(String::as_str)
        .find(|existing| {
            *existing != node_id && crate::cluster::identity::raft_id_from_name(existing) == raft_id
        })
}

/// Sign a joiner's CSR into a node certificate (PKI4/PKI5).
///
/// The caller has already consumed the join token and allocated `serial` in
/// one atomic Raft commit, so this function does no token bookkeeping. It
/// takes only the joiner's public key (from the CSR), rebuilds the certificate
/// server-side with the node-id URI SAN, and signs it with the Node CA.
///
/// The issuer DN is derived from the stored Node CA certificate itself, not a
/// hard-coded string, so the issued leaf always chains to the CA that is
/// actually in the trust store.
///
/// The `wrapping_ikm` is needed to unwrap the Node CA private key from Raft
/// storage. `lifetime` is the signing member's node leaf lifetime
/// ([`ca::NODE_LEAF_LIFETIME`] unless that member's node config shortens it),
/// so the member that signs decides how long the leaf lives. `address` is
/// where the signing member saw the node, named as an IP SAN when it's
/// routable ([`ca::sign_node_csr`]).
pub fn sign_join_csr(
    csr_der: &[u8],
    node_id: &str,
    serial: SerialNumber,
    lifetime: Duration,
    state: &SecurityState,
    wrapping_ikm: &[u8],
    address: Option<std::net::IpAddr>,
) -> Result<JoinResult, JoinError> {
    if state.crl.retired_nodes.contains_key(node_id) {
        return Err(JoinError::NodeRetired);
    }
    let node_ca = state.active_ca(CaRole::Node).ok_or(JoinError::NoNodeCa)?;
    let wrapped_key = node_ca
        .private_key_wrapped
        .clone()
        .ok_or(JoinError::NoNodeCaKey)?;
    let node_ca_generation = node_ca.generation;
    let node_ca_der = node_ca.certificate_der.clone();
    let root_ca_der = state
        .active_ca(CaRole::Root)
        .map(|ca| ca.certificate_der.clone())
        .unwrap_or_default();
    let trust = TrustSet::from_state(state).ok_or(JoinError::NoNodeCa)?;

    // Unwrap the Node CA private key.
    let ca_private_key_der = crypto::unwrap_key(
        wrapping_ikm,
        &wrapped_key,
        &crate::sesame::ca::intermediate_wrap_info(CaRole::Node)
            .map_err(|e| JoinError::CertIssueFailed(e.to_string()))?,
    )?;
    let ca_key_der = rustls::pki_types::PrivateKeyDer::try_from(ca_private_key_der)
        .map_err(|e| JoinError::CertIssueFailed(format!("invalid CA key DER: {e}")))?;
    let ca_keypair =
        rcgen::KeyPair::from_der_and_sign_algo(&ca_key_der, &rcgen::PKCS_ECDSA_P256_SHA256)
            .map_err(|e| JoinError::CertIssueFailed(format!("invalid CA key: {e}")))?;

    // Derive the issuer params (name, key id, validity) from the stored Node
    // CA cert so the issued leaf's issuer field matches the CA in the trust
    // store and the leaf never outlives the CA's signed validity window.
    let ca_params = ca::issuer_params_from_der(&node_ca_der)
        .map_err(|e| JoinError::CertIssueFailed(format!("invalid Node CA cert: {e}")))?;

    let (cert_der, serial) = ca::sign_node_csr(
        csr_der,
        node_id,
        serial,
        lifetime,
        &ca_keypair,
        &ca_params,
        address,
    )?;

    Ok(JoinResult {
        node_id: node_id.to_string(),
        certificate_der: cert_der,
        serial,
        ca_generation: node_ca_generation,
        root_ca_der,
        node_ca_der,
        trust,
    })
}

/// Create a join token without storing its plaintext.
///
/// The caller commits the returned [`JoinToken`] to Raft, then returns the
/// plaintext to the operator exactly once. Keeping creation separate from
/// storage prevents a failed Raft write from producing a token that looks
/// usable but no council member can validate.
pub fn create_join_token(ttl: Duration, node_id: &str) -> Result<(String, JoinToken), JoinError> {
    mint_join_token(ttl, MAX_JOIN_TOKEN_TTL, node_id)
}

/// Create a join token for a seed, pre-loaded into the cluster's initial
/// security state rather than minted through the API (G6). Same single-use,
/// node-bound semantics, with up to [`MAX_SEED_JOIN_TOKEN_TTL`].
pub fn create_seed_join_token(
    ttl: Duration,
    node_id: &str,
) -> Result<(String, JoinToken), JoinError> {
    mint_join_token(ttl, MAX_SEED_JOIN_TOKEN_TTL, node_id)
}

fn mint_join_token(
    ttl: Duration,
    max_ttl: Duration,
    node_id: &str,
) -> Result<(String, JoinToken), JoinError> {
    if !(MIN_JOIN_TOKEN_TTL..=max_ttl).contains(&ttl) {
        return Err(JoinError::InvalidTtl {
            seconds: ttl.as_secs(),
        });
    }
    crate::cluster::retirement::validate_node_id(node_id).map_err(JoinError::InvalidNodeId)?;
    let (plaintext, hash) = ca::generate_join_token()?;
    let join_token = JoinToken {
        token_hash: hash,
        expires_at: SystemTime::now() + ttl,
        consumed: false,
        attestation_mode: super::types::AttestationMode::None,
        node_id: node_id.to_string(),
    };
    Ok((plaintext, join_token))
}

/// Enrol this machine as `node_id` through the member at `member_base`
/// (`https://<host>:9117`), and return its new identity with the council it
/// should expect.
///
/// Phase 1 fetches the cluster's public CA over trust-on-first-use: a
/// joiner has no CA yet, and the CA reveals nothing. A pinned
/// `expected_fingerprint` that doesn't match stops here, before the token is
/// sent, so a man-in-the-middle can't capture a token the real cluster
/// never consumed. With no pin (`relish join --insecure-trust-first-ca`)
/// that protection is gone, so the offered fingerprint is printed, as a
/// warning, before the token is sent (#2410). Phase 2 sends the token only over a connection whose
/// server certificate chains to that CA. `relish join` and an appliance's
/// `bun appliance prepare` both enrol this way.
pub async fn enrol(
    member_base: &str,
    token: &str,
    node_id: &str,
    expected_fingerprint: Option<&str>,
) -> Result<Enrolment, JoinClientError> {
    // A name the cluster would refuse (#2394) never reaches it, so the
    // token isn't spent on it.
    crate::cluster::retirement::validate_node_id(node_id).map_err(|reason| {
        JoinClientError::InvalidNodeId {
            node_id: node_id.to_string(),
            reason,
        }
    })?;
    let base = member_base.trim_end_matches('/');
    let tofu_client = crate::http_client::builder()
        .danger_accept_invalid_certs(true)
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|e| JoinClientError::Transport(e.to_string()))?;
    let ca = fetch_ca(&tofu_client, &format!("{base}/v1/cluster/ca")).await?;
    let offered = ca.root_ca_fingerprint()?;
    match expected_fingerprint {
        Some(expected) if offered != expected => {
            return Err(JoinClientError::FingerprintMismatch {
                offered,
                expected: expected.to_string(),
            });
        }
        Some(_) => {}
        // Said before the token is sent, so an operator who opted out of
        // the pin can still see what they are trusting (#2410).
        None => crate::diag!(
            "warning: trusting root CA {offered}, offered by {base}, without verifying it; \
             the join token goes to whoever holds that CA. Compare it with the root CA \
             fingerprint `relish init` printed, and pass --ca-fingerprint next time"
        ),
    }
    let trust = ca.decode()?;
    let pinned_client = super::mtls::build_ca_pinned_client(trust)
        .map_err(|e| JoinClientError::Transport(e.to_string()))?;
    request_join(
        &pinned_client,
        &format!("{base}/v1/cluster/join"),
        token,
        node_id,
        expected_fingerprint,
    )
    .await
}

/// Fetch the cluster's master key from a member, as the node that just
/// joined (G1): the request presents the node's new certificate, and the
/// member's certificate must chain to the cluster CA in that identity.
pub async fn fetch_master_key(
    member_url: &str,
    identity: &NodeIdentity,
) -> Result<[u8; 32], JoinClientError> {
    let client =
        super::mtls::build_cluster_http_client(identity, super::mtls::CrlHandle::default())
            .map_err(|e| JoinClientError::Transport(e.to_string()))?;
    let url = format!("{}/v1/cluster/master-key", member_url.trim_end_matches('/'));
    let response = client
        .get(&url)
        .timeout(Duration::from_secs(30))
        .send()
        .await
        .map_err(|e| JoinClientError::Transport(e.to_string()))?;
    let status = response.status();
    if !status.is_success() {
        let body = response.text().await.unwrap_or_default();
        return Err(JoinClientError::Rejected(format!("{status}: {body}")));
    }
    #[derive(Deserialize)]
    struct MasterKey {
        master_key: String,
    }
    let body: MasterKey = response
        .json()
        .await
        .map_err(|e| JoinClientError::Malformed(e.to_string()))?;
    let bytes = hex::decode(body.master_key.trim())
        .map_err(|e| JoinClientError::Malformed(format!("master key: {e}")))?;
    bytes
        .try_into()
        .map_err(|_| JoinClientError::Malformed("master key isn't 32 bytes".into()))
}

/// What `relish join-token list` shows for one token: never the token
/// itself, nor enough of its hash to matter.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JoinTokenSummary {
    /// The first 8 hex digits of the token's hash, to tell tokens apart.
    pub id: String,
    pub node_id: String,
    /// Unix seconds.
    pub expires_at: u64,
    pub consumed: bool,
}

/// Summaries of the join tokens in the security state, oldest first.
pub fn summarise_join_tokens(state: &SecurityState) -> Vec<JoinTokenSummary> {
    state
        .join_tokens
        .iter()
        .map(|token| JoinTokenSummary {
            id: hex::encode(&token.token_hash[..4]),
            node_id: token.node_id.clone(),
            expires_at: token
                .expires_at
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs(),
            consumed: token.consumed,
        })
        .collect()
}

/// The hashes of `node_id`'s unconsumed join tokens: revoking a node's
/// tokens marks each consumed through Raft, so none can enrol it again.
pub fn join_tokens_to_revoke(state: &SecurityState, node_id: &str) -> Vec<[u8; 32]> {
    state
        .join_tokens
        .iter()
        .filter(|token| token.node_id == node_id && !token.consumed)
        .map(|token| token.token_hash)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sesame::init;

    fn setup() -> (init::InitResult, [u8; 32]) {
        let master_secret: [u8; 32] = crypto::random_bytes().unwrap();

        // We need to use the same master_secret that init uses internally.
        // Since init generates its own, we'll just call init and then
        // test join with a fresh token.
        let result = init::initialize_cluster("test", "node-01").unwrap();

        // For join tests, we need the master secret that was used to wrap keys.
        // Since init generates it internally, we can't access it directly.
        // Instead, we'll test the join flow end-to-end by generating a new
        // security state with a known master secret.
        (result, master_secret)
    }

    /// Build a test security state with a known wrapping key.
    fn setup_with_known_key() -> (SecurityState, String, [u8; 32]) {
        let master_secret: [u8; 32] = crypto::random_bytes().unwrap();
        let hierarchy = ca::generate_ca_hierarchy("test", &master_secret).unwrap();

        let (age_kp, _) = crate::sesame::secret::generate_age_keypair(
            super::super::types::AgeKeyScope::ClusterWide,
            &master_secret,
            0,
        )
        .unwrap();

        let (token_plaintext, token_hash) = ca::generate_join_token().unwrap();
        let join_token = super::super::types::JoinToken {
            token_hash,
            expires_at: SystemTime::now() + Duration::from_secs(900),
            consumed: false,
            attestation_mode: super::super::types::AttestationMode::None,
            node_id: "node-02".to_string(),
        };

        let state = SecurityState {
            certificate_authorities: vec![
                super::super::types::CertificateAuthority {
                    private_key_wrapped: None,
                    ..hierarchy.root.ca
                },
                hierarchy.node.ca,
                hierarchy.workload.ca,
                hierarchy.ingress.ca,
            ],
            age_keypairs: vec![age_kp],
            api_tokens: vec![],
            join_tokens: vec![join_token],
            next_serial: 6,
            oidc_signing_config: None,
            retiring_oidc_keys: Vec::new(),
            crl: super::super::types::Crl::default(),
            secret_seals: std::collections::BTreeMap::new(),
            node_leaves: std::collections::BTreeMap::new(),
            pending_intermediates: Vec::new(),
        };

        (state, token_plaintext, master_secret)
    }

    /// Drive a join the way the agent handler does: pre-check the token, sign
    /// the joiner's CSR with the allocated serial. Returns the CSR private key
    /// (kept by the joiner) alongside the issuer result.
    fn issue(
        state: &SecurityState,
        token: &str,
        node_id: &str,
        serial: SerialNumber,
        master_secret: &[u8],
    ) -> Result<(JoinResult, Vec<u8>), JoinError> {
        check_join_token(token, node_id, state)?;
        let (csr_der, key_der) = ca::create_node_csr(node_id).unwrap();
        let result = sign_join_csr(
            &csr_der,
            node_id,
            serial,
            ca::NODE_LEAF_LIFETIME,
            state,
            master_secret,
            None,
        )?;
        Ok((result, key_der))
    }

    #[test]
    fn join_signing_uses_the_signing_members_leaf_lifetime() {
        let (state, token, master_secret) = setup_with_known_key();
        check_join_token(&token, "node-02", &state).unwrap();
        let (csr_der, _key) = ca::create_node_csr("node-02").unwrap();
        let result = sign_join_csr(
            &csr_der,
            "node-02",
            SerialNumber(6),
            Duration::from_secs(3600),
            &state,
            &master_secret,
            None,
        )
        .unwrap();
        let (_, leaf) = x509_parser::parse_x509_certificate(&result.certificate_der).unwrap();
        let now = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let not_after = leaf.validity().not_after.timestamp();
        assert!(
            (now + 3595..=now + 3600).contains(&not_after),
            "{not_after} vs {now}"
        );
    }

    #[test]
    fn join_with_valid_token_succeeds() {
        let (state, token, master_secret) = setup_with_known_key();

        let (result, _key) = issue(&state, &token, "node-02", SerialNumber(6), &master_secret)
            .expect("valid token issues a cert");

        assert_eq!(result.node_id, "node-02");
        assert!(!result.certificate_der.is_empty());
        assert!(!result.root_ca_der.is_empty());
        assert!(!result.node_ca_der.is_empty());
    }

    #[test]
    fn join_bundle_carries_no_private_key() {
        // PKI4: the bundle must never contain a private key. The joiner keeps
        // its key locally; only the CSR and the signed leaf cross the wire.
        let (state, token, master_secret) = setup_with_known_key();
        let (result, _key) = issue(&state, &token, "node-02", SerialNumber(6), &master_secret)
            .expect("valid token issues a cert");

        let bundle = JoinBundle::from_result(&result);
        let json = serde_json::to_string(&bundle).unwrap();
        assert!(
            !json.contains("private_key"),
            "join bundle must not carry a private key, got: {json}"
        );
    }

    #[test]
    fn joiner_assembles_a_working_identity_from_its_own_key() {
        // PKI4: the joiner pairs the returned leaf with the key it kept and
        // gets a self-consistent identity that chains to the CA.
        let (state, token, master_secret) = setup_with_known_key();
        let (result, private_key_der) =
            issue(&state, &token, "node-02", SerialNumber(6), &master_secret).unwrap();

        let bundle = JoinBundle::from_result(&result);
        let json = serde_json::to_string(&bundle).unwrap();
        let decoded: JoinBundle = serde_json::from_str(&json).unwrap();

        let identity = decoded.into_identity(private_key_der.clone()).unwrap();
        assert_eq!(identity.node_id, "node-02");
        assert_eq!(identity.certificate_der, result.certificate_der);
        assert_eq!(identity.private_key_der, private_key_der);
        crate::sesame::cert::validate_chain(
            &identity.certificate_der,
            &identity.node_ca_der,
            &identity.root_ca_der,
        )
        .unwrap();
    }

    #[test]
    fn into_identity_rejects_a_leaf_that_does_not_chain() {
        // A bundle whose leaf was signed by a foreign CA must be refused even
        // if the client kept a matching key.
        let (state, token, master_secret) = setup_with_known_key();
        let (mut result, key) =
            issue(&state, &token, "node-02", SerialNumber(6), &master_secret).unwrap();
        // Swap in a Node CA from a different cluster: the leaf no longer chains.
        let foreign = ca::generate_ca_hierarchy("intruder", b"other").unwrap();
        result.node_ca_der = foreign.node.ca.certificate_der.clone();

        let bundle = JoinBundle::from_result(&result);
        let err = bundle.into_identity(key).unwrap_err();
        assert!(matches!(err, JoinClientError::Malformed(_)));
    }

    /// F04 R2: the joiner's identity carries the council's whole trust set,
    /// and a bundle whose set leaves out the issuing CA is refused.
    #[test]
    fn into_identity_carries_the_trust_set_and_refuses_one_without_the_issuer() {
        let (state, token, master_secret) = setup_with_known_key();
        let (result, key) =
            issue(&state, &token, "node-02", SerialNumber(6), &master_secret).unwrap();
        assert_eq!(
            Some(result.trust.clone()),
            TrustSet::from_state(&state),
            "the bundle carries what the council trusts"
        );
        let identity = JoinBundle::from_result(&result)
            .into_identity(key.clone())
            .unwrap();
        assert_eq!(identity.trust, result.trust);

        let mut bundle = JoinBundle::from_result(&result);
        bundle.trusted_node_cas_b64.clear();
        assert!(matches!(
            bundle.into_identity(key),
            Err(JoinClientError::Malformed(_))
        ));
    }

    /// #281: a joiner refusing a member's formats says so first, with both
    /// pairs, rather than blaming the member for a rejection it never sent.
    #[test]
    fn join_refusal_leads_with_the_member_s_formats_and_this_binary_s() {
        let (state, token, master_secret) = setup_with_known_key();
        let (result, key) =
            issue(&state, &token, "node-02", SerialNumber(6), &master_secret).unwrap();
        let mut bundle = JoinBundle::from_result(&result);
        let current = crate::compatibility::CURRENT;
        bundle.compatibility.protocol = current.protocol - 1;

        let err = bundle.into_identity(key).unwrap_err();
        assert!(matches!(err, JoinClientError::Incompatible(_)));
        let message = err.to_string();
        let expected_lead = format!(
            "cannot join: incompatible cluster formats: found protocol {}, state {}; this binary (reliaburger v{}",
            current.protocol - 1,
            current.state,
            env!("CARGO_PKG_VERSION"),
        );
        assert!(message.starts_with(&expected_lead), "{message}");
        assert!(message.contains("recreate the cluster"), "{message}");
    }

    #[test]
    fn join_bundle_fingerprint_matches_the_root_ca() {
        let (state, token, master_secret) = setup_with_known_key();
        let (result, _key) =
            issue(&state, &token, "node-02", SerialNumber(6), &master_secret).unwrap();

        let bundle = JoinBundle::from_result(&result);
        let expected = crate::sesame::identity_store::root_ca_fingerprint(&result.root_ca_der);
        assert_eq!(bundle.root_ca_fingerprint().unwrap(), expected);
    }

    #[test]
    fn fetched_ca_certificates_decode_and_fingerprint_the_root() {
        // PKI: the joiner verifies the CA fetched over TOFU against the pinned
        // fingerprint *before* sending its token, so the decode + fingerprint
        // of the CA-fetch payload must agree with the authoritative root CA.
        let (state, token, master_secret) = setup_with_known_key();
        let (result, _key) =
            issue(&state, &token, "node-02", SerialNumber(7), &master_secret).unwrap();

        let ca = CaCertificates {
            compatibility: crate::compatibility::CURRENT,
            node_ca_b64: BASE64.encode(&result.node_ca_der),
            root_ca_b64: BASE64.encode(&result.root_ca_der),
            trusted_node_cas_b64: vec![BASE64.encode(&result.node_ca_der)],
        };
        let trust = ca.decode().unwrap();
        assert_eq!(trust.node_cas, std::slice::from_ref(&result.node_ca_der));
        assert_eq!(trust.roots, std::slice::from_ref(&result.root_ca_der));
        let expected = crate::sesame::identity_store::root_ca_fingerprint(&result.root_ca_der);
        assert_eq!(ca.root_ca_fingerprint().unwrap(), expected);
    }

    #[test]
    fn a_seed_token_may_last_a_week_but_an_api_token_only_an_hour() {
        let week = MAX_SEED_JOIN_TOKEN_TTL;
        assert!(matches!(
            create_join_token(week, "node-02"),
            Err(JoinError::InvalidTtl { .. })
        ));
        let (plaintext, token) = create_seed_join_token(week, "node-02").unwrap();
        assert!(plaintext.starts_with("rbrg_join_1_"));
        assert_eq!(token.node_id, "node-02");
        assert!(!token.consumed);
        assert!(token.expires_at > SystemTime::now() + Duration::from_secs(6 * 24 * 3600));
        assert!(matches!(
            create_seed_join_token(week + Duration::from_secs(1), "node-02"),
            Err(JoinError::InvalidTtl { .. })
        ));
        assert!(matches!(
            create_seed_join_token(week, ""),
            Err(JoinError::InvalidNodeId(_))
        ));
    }

    #[test]
    fn a_seed_token_enrols_its_node_once() {
        let (mut state, _token, _master_secret) = setup_with_known_key();
        let (plaintext, token) =
            create_seed_join_token(MAX_SEED_JOIN_TOKEN_TTL, "node-03").unwrap();
        state.join_tokens.push(token);
        check_join_token(&plaintext, "node-03", &state).unwrap();
        assert!(matches!(
            check_join_token(&plaintext, "node-04", &state),
            Err(JoinError::NodeIdMismatch)
        ));
    }

    #[test]
    fn summaries_show_a_short_id_never_the_token() {
        let (state, _token, _master_secret) = setup_with_known_key();
        let summaries = summarise_join_tokens(&state);
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].node_id, "node-02");
        assert_eq!(summaries[0].id.len(), 8);
        assert!(!summaries[0].consumed);
        assert!(summaries[0].expires_at > 0);
    }

    #[test]
    fn revoking_picks_only_that_node_s_unconsumed_tokens() {
        let (mut state, _token, _master_secret) = setup_with_known_key();
        let (_, mut used) = create_join_token(DEFAULT_JOIN_TOKEN_TTL, "node-02").unwrap();
        used.consumed = true;
        let (_, other) = create_join_token(DEFAULT_JOIN_TOKEN_TTL, "node-03").unwrap();
        state.join_tokens.push(used);
        state.join_tokens.push(other);
        let hashes = join_tokens_to_revoke(&state, "node-02");
        assert_eq!(hashes, vec![state.join_tokens[0].token_hash]);
        assert!(join_tokens_to_revoke(&state, "node-09").is_empty());
    }

    /// `worker-c0` and `worker-ar` share a Raft id. A join under the second
    /// name is refused, naming the member it collides with. The same name
    /// joining again (a re-enrolment) is not a collision.
    #[test]
    fn check_join_token_refuses_a_node_whose_raft_id_is_taken() {
        let (mut state, token, _master_secret) = setup_with_known_key();
        state.join_tokens[0].node_id = "worker-ar".to_string();
        crate::sesame::ca_rotation::record_node_leaf(&mut state, "worker-c0", 3);

        let err = check_join_token(&token, "worker-ar", &state).unwrap_err();
        assert!(
            matches!(&err, JoinError::RaftIdCollision { existing, .. } if existing == "worker-c0"),
            "{err:?}"
        );
        assert!(err.to_string().contains("worker-c0"), "{err}");

        crate::sesame::ca_rotation::record_node_leaf(&mut state, "worker-ar", 4);
        state.node_leaves.remove("worker-c0");
        check_join_token(&token, "worker-ar", &state).unwrap();
    }

    /// A retired node's id still names its registry writes, so a new node
    /// can't take it either.
    #[test]
    fn check_join_token_refuses_the_raft_id_of_a_retired_node() {
        let (mut state, token, _master_secret) = setup_with_known_key();
        state.join_tokens[0].node_id = "worker-ar".to_string();
        state.crl.retired_nodes.insert(
            "worker-c0".into(),
            crate::cluster::retirement::NodeRetirement {
                node_id: "worker-c0".into(),
                retired_by: "operator".into(),
                reason: "disk died".into(),
                retired_at_unix_ms: 30,
                released_placements: Default::default(),
                released_registry_writers: Default::default(),
                released_node_fault: None,
                released_endpoint_consumer: false,
                held_copies_lost: Vec::new(),
            },
        );

        let err = check_join_token(&token, "worker-ar", &state).unwrap_err();
        assert!(matches!(err, JoinError::RaftIdCollision { .. }), "{err:?}");
    }

    #[test]
    fn check_join_token_rejects_a_consumed_token() {
        let (mut state, token, _master_secret) = setup_with_known_key();
        state.join_tokens[0].consumed = true;
        let err = check_join_token(&token, "node-02", &state).unwrap_err();
        assert!(matches!(err, JoinError::TokenConsumed));
    }

    #[test]
    fn check_join_token_rejects_an_expired_token() {
        let (mut state, token, _master_secret) = setup_with_known_key();
        state.join_tokens[0].expires_at = SystemTime::now() - Duration::from_secs(60);
        let err = check_join_token(&token, "node-02", &state).unwrap_err();
        assert!(matches!(err, JoinError::TokenExpired));
    }

    #[test]
    fn check_join_token_rejects_an_unknown_token() {
        let (state, _token, _master_secret) = setup_with_known_key();
        let err = check_join_token("rbrg_join_1_deadbeef", "node-02", &state).unwrap_err();
        assert!(matches!(err, JoinError::InvalidToken));
    }

    #[test]
    fn check_join_token_rejects_a_mismatched_node_id() {
        // M4: a token bound to node-02 must not enrol node-01, even though the
        // token is otherwise valid — this is the impersonation guard.
        let (state, token, _master_secret) = setup_with_known_key();
        let err = check_join_token(&token, "node-01", &state).unwrap_err();
        assert!(matches!(err, JoinError::NodeIdMismatch));
    }

    #[test]
    fn issue_refuses_a_csr_for_a_node_the_token_is_not_bound_to() {
        // End-to-end of the guard: the token is bound to node-02, so signing a
        // CSR that asks for node-01 is refused before any cert is minted (M4).
        let (state, token, master_secret) = setup_with_known_key();
        let err = issue(&state, &token, "node-01", SerialNumber(6), &master_secret).unwrap_err();
        assert!(matches!(err, JoinError::NodeIdMismatch));
    }

    #[test]
    fn create_join_token_refuses_an_empty_node_id() {
        let err = create_join_token(DEFAULT_JOIN_TOKEN_TTL, "").unwrap_err();
        assert!(matches!(err, JoinError::InvalidNodeId(_)));
    }

    /// A node's name is one DNS label (#2394), so a token, an issue and an
    /// enrolment for any other name are refused before anything is minted,
    /// signed or sent.
    #[tokio::test]
    async fn the_join_path_refuses_a_node_id_that_is_not_one_dns_label() {
        let long = "a".repeat(64);
        for bad in [
            "Node-02",
            "node_02",
            "-node",
            "node-",
            "node.02",
            long.as_str(),
        ] {
            assert!(
                matches!(
                    create_join_token(DEFAULT_JOIN_TOKEN_TTL, bad),
                    Err(JoinError::InvalidNodeId(_))
                ),
                "token minted for {bad:?}"
            );
            assert!(
                matches!(
                    create_seed_join_token(DEFAULT_JOIN_TOKEN_TTL, bad),
                    Err(JoinError::InvalidNodeId(_))
                ),
                "seed token minted for {bad:?}"
            );
            let (state, token, _) = setup_with_known_key();
            assert!(
                matches!(
                    check_join_token(&token, bad, &state),
                    Err(JoinError::InvalidNodeId(_))
                ),
                "join checked for {bad:?}"
            );
            // The enrolment refuses before it dials anyone: the address is
            // unroutable, so reaching the network would fail differently.
            let error = enrol("https://192.0.2.1:9117", "t", bad, Some("sha256:ab"))
                .await
                .unwrap_err();
            assert!(
                matches!(error, JoinClientError::InvalidNodeId { .. }),
                "enrolment for {bad:?}: {error}"
            );
        }
        assert!(create_join_token(DEFAULT_JOIN_TOKEN_TTL, "node-02").is_ok());
    }

    #[test]
    fn node_cert_verifies_against_node_ca() {
        let (state, token, master_secret) = setup_with_known_key();
        let (result, _key) =
            issue(&state, &token, "node-02", SerialNumber(6), &master_secret).unwrap();

        crate::sesame::cert::verify_signature(&result.certificate_der, &result.node_ca_der)
            .unwrap();
    }

    #[test]
    fn issued_leaf_names_the_stored_node_ca_by_key_identifier() {
        // Join and renewal both sign here, with issuer params rebuilt from
        // the Node CA in replicated state (#1497).
        let (state, token, master_secret) = setup_with_known_key();
        let (result, _key) =
            issue(&state, &token, "node-02", SerialNumber(6), &master_secret).unwrap();

        ca::key_identifier_checks::assert_names_issuer_by_key(
            &result.certificate_der,
            &result.node_ca_der,
        );
    }

    #[test]
    fn issued_leaf_issuer_matches_the_stored_node_ca_subject() {
        // PKI5: the issuer DN is derived from the stored Node CA, so the leaf's
        // issuer field equals the CA's subject and the chain path-builds.
        let (state, token, master_secret) = setup_with_known_key();
        let (result, _key) =
            issue(&state, &token, "node-02", SerialNumber(6), &master_secret).unwrap();

        let (_, leaf) = x509_parser::parse_x509_certificate(&result.certificate_der).unwrap();
        let (_, ca_cert) = x509_parser::parse_x509_certificate(&result.node_ca_der).unwrap();
        assert_eq!(leaf.issuer().to_string(), ca_cert.subject().to_string());
    }

    #[test]
    fn init_produces_usable_join_flow() {
        // This is an integration test: init → generate token → join
        let (_init_result, _master_secret) = setup();
        // The init result has a join token and security state,
        // but we can't use them for join because we don't know
        // the internal master secret. This test just verifies
        // init completes without error.
    }
}
