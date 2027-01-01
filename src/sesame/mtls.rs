//! Mutual TLS configuration for inter-node communication.
//!
//! Builds rustls `ClientConfig` and `ServerConfig` that require both
//! sides to present valid node certificates signed by the Node CA.
//!
//! Two things distinguish these from stock rustls configs:
//!
//! - Node certificates are signed by the **Node CA intermediate**, so both
//!   sides present `[leaf, node-ca]` — WebPKI needs the intermediate to
//!   build a path to the Root CA trust anchor.
//! - Revocation comes from the Raft-replicated [`Crl`], shared through a
//!   [`CrlHandle`], not from X.509 CRL files. Every handshake re-reads the
//!   handle, so a change to the council's CRL takes effect on the next
//!   connection without rebuilding any config. Two things change it: a
//!   `DecommissionNode` entry retires a node's identity, and a council
//!   recovery lists the serials it revoked (the recovery identity it
//!   spent and the leaf that identity replaced) in the state it restores.
//!
//! The client side uses [`PinnedChainServerVerifier`], which checks the chain
//! against the pinned cluster CAs and skips hostname verification (peers are
//! dialled by gossip IP, not by DNS name). When the caller knows which node it
//! is dialling — the Raft transport does — it builds the verifier in *bound*
//! mode, which also asserts the peer leaf carries the matching node-id URI SAN
//! (`spiffe://reliaburger/node/<id>`, PKI3). That lifts the guarantee from "a
//! valid, unrevoked Node-CA certificate" to "the specific node I meant to
//! reach", so one compromised node can't impersonate another. Callers that
//! dial by address only (reporting, node-to-node API) stay on the CA-pin +
//! CRL guarantee.

use std::sync::{Arc, RwLock};

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{ClientConfig, DigitallySignedStruct, RootCertStore, ServerConfig, SignatureScheme};

use super::cert::{self, CertError};
use super::identity_store::NodeIdentity;
use super::trust::TrustSet;
use super::types::Crl;

/// Errors from mTLS operations.
#[derive(Debug, thiserror::Error)]
pub enum MtlsError {
    #[error("failed to build TLS config: {0}")]
    ConfigFailed(String),
    #[error("invalid certificate: {0}")]
    InvalidCert(String),
    #[error("invalid private key: {0}")]
    InvalidKey(String),
}

/// The peer's leaf certificate did not carry the node-id URI SAN we required
/// (PKI3). Carried inside a rustls `CertificateError::Other` so the handshake
/// fails with a diagnosable reason.
#[derive(Debug, thiserror::Error)]
#[error("peer node-id mismatch: expected {expected}, presented {presented:?}")]
struct NodeIdMismatch {
    expected: String,
    presented: Option<String>,
}

/// A shared, updatable view of the cluster CRL.
///
/// Verifiers hold a clone and re-read it on every handshake; the owner
/// (bun's security refresh ticker) replaces the contents whenever the
/// Raft-replicated `SecurityState.crl` changes.
#[derive(Debug, Clone, Default)]
pub struct CrlHandle {
    inner: Arc<RwLock<Crl>>,
}

impl CrlHandle {
    /// Create a handle seeded with the given CRL.
    pub fn new(crl: Crl) -> Self {
        Self {
            inner: Arc::new(RwLock::new(crl)),
        }
    }

    /// Replace the CRL contents (called from the security refresh ticker).
    pub fn update(&self, crl: Crl) {
        // A poisoned lock only means a writer panicked mid-update; the data
        // is a plain Vec swap, so recover rather than propagate the panic.
        let mut guard = self.inner.write().unwrap_or_else(|p| p.into_inner());
        *guard = crl;
    }

    /// Node identities the operator has permanently retired.
    pub fn retired_node_ids(&self) -> std::collections::BTreeSet<String> {
        let guard = self.inner.read().unwrap_or_else(|p| p.into_inner());
        guard.retired_nodes.keys().cloned().collect()
    }

    /// Check a certificate serial against the CRL.
    pub fn check(&self, serial: super::types::SerialNumber) -> Result<(), CertError> {
        let guard = self.inner.read().unwrap_or_else(|p| p.into_inner());
        cert::check_crl(serial, &guard)
    }

    /// Whether a chain a peer presented at an earlier handshake would still be
    /// admitted: no certificate in it revoked and no node in it retired.
    ///
    /// A handshake checks the CRL once. A connection that outlives it (the
    /// Raft transport keeps connections open, #928) calls this before each
    /// use, so a revocation still takes effect at the next RPC.
    pub fn admits(&self, chain: &[CertificateDer<'_>]) -> bool {
        let chain: Vec<&CertificateDer<'_>> = chain.iter().collect();
        self.check_chain(&chain).is_ok()
    }

    /// Check every certificate in a presented chain against the CRL.
    fn check_chain(&self, chain: &[&CertificateDer<'_>]) -> Result<(), rustls::Error> {
        for der in chain {
            if let Some(node_id) = node_id_from_leaf(der)
                && self
                    .inner
                    .read()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .retired_nodes
                    .contains_key(&node_id)
            {
                return Err(rustls::Error::InvalidCertificate(
                    rustls::CertificateError::Revoked,
                ));
            }
            let serial = cert::serial_from_der(der).map_err(cert_error_to_rustls)?;
            self.check(serial).map_err(cert_error_to_rustls)?;
        }
        Ok(())
    }
}

/// Where a verifier reads the CAs it trusts (F04 R2).
///
/// A listener or client built from a [`LiveNodeIdentity`] reads the live
/// identity's trust set on every handshake, so a trust set the security
/// refresh installs reaches existing listeners without a rebuild or a restart.
///
/// [`LiveNodeIdentity`]: super::credentials::LiveNodeIdentity
#[derive(Debug, Clone)]
pub enum TrustSource {
    /// A trust set fixed when the verifier was built.
    Fixed(Arc<TrustSet>),
    /// Whatever the live identity trusts at the moment of the handshake.
    Live(super::credentials::LiveNodeIdentity),
}

impl TrustSource {
    /// Trust exactly this set, for the life of the verifier.
    pub fn fixed(trust: TrustSet) -> Self {
        Self::Fixed(Arc::new(trust))
    }

    /// The trust set to verify this handshake against.
    pub fn current(&self) -> Arc<TrustSet> {
        match self {
            Self::Fixed(trust) => Arc::clone(trust),
            Self::Live(identity) => Arc::new(identity.snapshot().trust.clone()),
        }
    }
}

/// Map our certificate errors onto rustls's error vocabulary.
fn cert_error_to_rustls(err: CertError) -> rustls::Error {
    match err {
        CertError::Revoked { .. } => {
            rustls::Error::InvalidCertificate(rustls::CertificateError::Revoked)
        }
        CertError::Expired => rustls::Error::InvalidCertificate(rustls::CertificateError::Expired),
        CertError::NotYetValid => {
            rustls::Error::InvalidCertificate(rustls::CertificateError::NotValidYet)
        }
        CertError::ParseFailed(_) => {
            rustls::Error::InvalidCertificate(rustls::CertificateError::BadEncoding)
        }
        CertError::ChainInvalid(_) | CertError::IssuerMismatch(_) => {
            rustls::Error::InvalidCertificate(rustls::CertificateError::BadSignature)
        }
        CertError::NotCodeSigning | CertError::LeafIsCa => {
            rustls::Error::InvalidCertificate(rustls::CertificateError::BadEncoding)
        }
    }
}

/// A client-certificate verifier that builds a `WebPkiClientVerifier` over
/// the trusted Node CAs for each handshake, then rejects revoked
/// certificates.
///
/// Building per handshake is what lets the trust set change under a running
/// listener: two anchors are a couple of parsed certificates, and cluster
/// connections are few and long-lived.
#[derive(Debug)]
pub struct RevocationCheckingClientVerifier {
    trust: TrustSource,
    crl: CrlHandle,
    /// The Raft and reporting listeners require a client certificate; the
    /// API listener lets a client without one through to bearer or cookie
    /// authentication.
    mandatory: bool,
    provider: Arc<rustls::crypto::CryptoProvider>,
}

impl RevocationCheckingClientVerifier {
    fn new(trust: TrustSource, crl: CrlHandle, mandatory: bool) -> Self {
        Self {
            trust,
            crl,
            mandatory,
            provider: Arc::new(crate::tls_provider::ring()),
        }
    }
}

impl ClientCertVerifier for RevocationCheckingClientVerifier {
    // The hints name the acceptable CAs. Our clients pick their certificate
    // without them (they hold one node identity), and the anchors change
    // under us, so we send none.
    fn root_hint_subjects(&self) -> &[rustls::DistinguishedName] {
        &[]
    }

    fn offer_client_auth(&self) -> bool {
        true
    }

    fn client_auth_mandatory(&self) -> bool {
        self.mandatory
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        now: UnixTime,
    ) -> Result<ClientCertVerified, rustls::Error> {
        // Anchor on the **Node CAs**, not the roots. Node certs and workload
        // certs are both signed under the root, and node certs carry
        // ClientAuth EKU, so trusting a root would let a workload certificate
        // authenticate as a node. Anchoring on the Node CAs admits only certs
        // they issued directly (PKI2). During a rotation that's both of them.
        let trust = self.trust.current();
        let mut anchors = RootCertStore::empty();
        for node_ca in &trust.node_cas {
            anchors
                .add(CertificateDer::from(node_ca.clone()))
                .map_err(|_| {
                    rustls::Error::InvalidCertificate(rustls::CertificateError::BadEncoding)
                })?;
        }
        let webpki = rustls::server::WebPkiClientVerifier::builder_with_provider(
            Arc::new(anchors),
            Arc::clone(&self.provider),
        )
        .build()
        .map_err(|error| rustls::Error::General(format!("client verifier: {error}")))?;
        let verified = webpki.verify_client_cert(end_entity, intermediates, now)?;
        let mut chain: Vec<&CertificateDer<'_>> = vec![end_entity];
        chain.extend(intermediates.iter());
        self.crl.check_chain(&chain)?;
        Ok(verified)
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// A server-certificate verifier for cluster peers.
///
/// Validates the presented certificate against the **pinned** Node CAs and
/// roots of this node's trust set (any trusted Node CA under any trusted
/// root), checks the CRL, and skips hostname verification (peers are dialled
/// by gossip IP, not by a DNS name).
///
/// When `expected_node_id` is set (PKI3), the verifier additionally asserts
/// that the peer leaf carries the matching node-id URI SAN
/// (`spiffe://reliaburger/node/<id>`). That turns the guarantee from "some
/// valid, unrevoked Node-CA certificate" into "the specific node I meant to
/// reach", so one compromised node cannot present its own valid cert to
/// impersonate another. When it is `None` the check is CA-pin + CRL only,
/// which is what the join-time bootstrap and node-to-node API calls use.
#[derive(Debug)]
pub struct PinnedChainServerVerifier {
    trust: TrustSource,
    crl: CrlHandle,
    expected_node_id: Option<String>,
    provider: Arc<rustls::crypto::CryptoProvider>,
}

impl PinnedChainServerVerifier {
    /// Build a verifier pinned to the given trust set, without node-id
    /// binding (CA-pin + CRL only).
    pub fn new(trust: TrustSource, crl: CrlHandle) -> Self {
        Self {
            trust,
            crl,
            expected_node_id: None,
            provider: Arc::new(crate::tls_provider::ring()),
        }
    }

    /// Build a verifier that also binds the connection to `expected_node_id`
    /// (PKI3): the peer leaf must carry the matching node-id URI SAN.
    pub fn new_bound(trust: TrustSource, crl: CrlHandle, expected_node_id: String) -> Self {
        Self {
            trust,
            crl,
            expected_node_id: Some(expected_node_id),
            provider: Arc::new(crate::tls_provider::ring()),
        }
    }
}

/// Extract the node id from a leaf certificate's node-id URI SAN, if present.
pub(crate) fn node_id_from_leaf(der: &CertificateDer<'_>) -> Option<String> {
    use x509_parser::prelude::*;
    let (_, cert) = X509Certificate::from_der(der).ok()?;
    let san = cert.subject_alternative_name().ok().flatten()?;
    for name in &san.value.general_names {
        if let x509_parser::extensions::GeneralName::URI(uri) = name
            && let Some(id) = super::ca::node_id_from_spiffe_uri(uri)
        {
            return Some(id.to_string());
        }
    }
    None
}

impl ServerCertVerifier for PinnedChainServerVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        // Chain checks run against the pinned CAs, not whatever
        // intermediates the peer chose to present.
        let trust = self.trust.current();
        let chain = trust
            .validate_node_leaf(end_entity)
            .map_err(cert_error_to_rustls)?;
        self.crl.check_chain(&[end_entity])?;
        let node_ca_serial = cert::serial_from_der(chain.node_ca).map_err(cert_error_to_rustls)?;
        self.crl
            .check(node_ca_serial)
            .map_err(cert_error_to_rustls)?;

        // PKI3: bind to the expected node id when one was threaded through.
        if let Some(expected) = &self.expected_node_id {
            let presented = node_id_from_leaf(end_entity).ok_or_else(|| {
                rustls::Error::InvalidCertificate(rustls::CertificateError::Other(
                    rustls::OtherError(Arc::new(NodeIdMismatch {
                        expected: expected.clone(),
                        presented: None,
                    })),
                ))
            })?;
            if &presented != expected {
                return Err(rustls::Error::InvalidCertificate(
                    rustls::CertificateError::Other(rustls::OtherError(Arc::new(NodeIdMismatch {
                        expected: expected.clone(),
                        presented: Some(presented),
                    }))),
                ));
            }
        }

        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// Build a rustls `ServerConfig` that requires client certificates.
///
/// The server presents `[node cert, node CA]` and verifies that connecting
/// clients present an unrevoked certificate chaining to the Root CA.
pub fn build_mtls_server_config(
    identity: &NodeIdentity,
    crl: CrlHandle,
) -> Result<Arc<ServerConfig>, MtlsError> {
    let trust = TrustSource::fixed(identity.trust.clone());
    server_config(identity, trust, crl, true)
}

/// A server config presenting `identity` whose client verifier trusts
/// `trust`. `mandatory` decides whether a client without a certificate is
/// refused (Raft, reporting) or let through to token authentication (API).
fn server_config(
    identity: &NodeIdentity,
    trust: TrustSource,
    crl: CrlHandle,
    mandatory: bool,
) -> Result<Arc<ServerConfig>, MtlsError> {
    // Install the ring crypto provider (idempotent)
    let _ = crate::tls_provider::ring().install_default();

    // Chain building goes through WebPKI over the trusted Node CAs;
    // revocation through the CRL handle.
    let client_verifier = Arc::new(RevocationCheckingClientVerifier::new(trust, crl, mandatory));

    let (chain, key) = identity_chain_and_key(identity)?;
    let mut config = crate::tls_provider::server_config_builder()
        .map_err(|e| MtlsError::ConfigFailed(e.to_string()))?
        .with_client_cert_verifier(client_verifier)
        .with_single_cert(chain, key)
        .map_err(|e| MtlsError::ConfigFailed(e.to_string()))?;

    // Disable session resumption: a resumed session skips client-cert
    // verification, which would let a freshly revoked node reconnect with
    // a ticket from before its revocation. Cluster connections are few and
    // long-lived, so the extra full handshakes are cheap.
    config.session_storage = Arc::new(rustls::server::NoServerSessionStorage {});
    config.send_tls13_tickets = 0;

    Ok(Arc::new(config))
}

/// Build a rustls `ServerConfig` for the agent API listener: it presents the
/// node certificate but treats client certs as **optional**.
///
/// The API is reached by the `relish` CLI and browsers, which have no node
/// certificate — they authenticate with a bearer token or a session cookie
/// over TLS. Node-to-node API calls present a node cert and are verified (and
/// CRL-checked) exactly as on the Raft transport; a client with no cert simply
/// gets an unauthenticated TLS connection, which the bearer/cookie layer then
/// handles.
pub fn build_api_server_config(
    identity: &NodeIdentity,
    crl: CrlHandle,
) -> Result<Arc<ServerConfig>, MtlsError> {
    // The same config as the required-mTLS listeners, with resumption off
    // for the same reason: peer API clients present node identities, and a
    // resumed session would skip the fresh CRL check.
    let trust = TrustSource::fixed(identity.trust.clone());
    server_config(identity, trust, crl, false)
}

/// Build a reqwest client for mutually authenticated node-to-node API calls.
///
/// The client verifies the peer against the pinned cluster CAs, checks the
/// live CRL and presents this node's certificate. API authorisation still uses
/// the service token; the certificate authenticates the transport peer.
pub fn build_cluster_http_client(
    identity: &NodeIdentity,
    crl: CrlHandle,
) -> Result<reqwest::Client, MtlsError> {
    build_cluster_http_client_with_bearer(identity, crl, None)
}

/// Build an HTTPS client that authenticates the **server** against a pinned CA
/// pair, presenting no client certificate.
///
/// Used by `relish join` for the second leg of the join handshake: once the
/// joiner has fetched and fingerprint-verified the cluster's CA certificates,
/// it sends its one-time token only over a connection proven to chain to that
/// CA. A man-in-the-middle without the cluster's key cannot present such a
/// chain, so the token never reaches an impostor. Hostname verification is
/// skipped (the same as node-to-node calls — members are dialled by IP), and an
/// empty CRL is used because a joiner has no revocation list yet.
pub fn build_ca_pinned_client(trust: TrustSet) -> Result<reqwest::Client, MtlsError> {
    let _ = crate::tls_provider::ring().install_default();
    let verifier = Arc::new(PinnedChainServerVerifier::new(
        TrustSource::fixed(trust),
        CrlHandle::new(Crl::default()),
    ));
    let tls = crate::tls_provider::client_config_builder()
        .map_err(|e| MtlsError::ConfigFailed(e.to_string()))?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();
    crate::http_client::builder()
        .use_preconfigured_tls(tls)
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .map_err(|e| MtlsError::ConfigFailed(format!("ca-pinned client: {e}")))
}

/// Like [`build_cluster_http_client`], but attaches `bearer` as a default
/// `Authorization: Bearer` header on every request.
///
/// The Pickle registry authorises node-to-node replication by the internal
/// service token, not by the client certificate, so the replication client
/// must present the token even under mTLS (M2). Passing `None` behaves
/// exactly like [`build_cluster_http_client`].
pub fn build_cluster_http_client_with_bearer(
    identity: &NodeIdentity,
    crl: CrlHandle,
    bearer: Option<&str>,
) -> Result<reqwest::Client, MtlsError> {
    let _ = crate::tls_provider::ring().install_default();
    let verifier = Arc::new(PinnedChainServerVerifier::new(
        TrustSource::fixed(identity.trust.clone()),
        crl,
    ));
    let (chain, key) = identity_chain_and_key(identity)?;
    let tls = crate::tls_provider::client_config_builder()
        .map_err(|e| MtlsError::ConfigFailed(e.to_string()))?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_client_auth_cert(chain, key)
        .map_err(|e| MtlsError::ConfigFailed(e.to_string()))?;
    cluster_http_client(tls, bearer)
}

fn cluster_http_client(
    tls: ClientConfig,
    bearer: Option<&str>,
) -> Result<reqwest::Client, MtlsError> {
    // Peer API authority is resolved explicitly; redirects must not replay receipts or tokens.
    let mut builder = crate::http_client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(crate::cluster::http::PEER_CONNECT_TIMEOUT)
        .use_preconfigured_tls(tls);
    if let Some(headers) = bearer_default_headers(bearer)? {
        builder = builder.default_headers(headers);
    }
    builder
        .build()
        .map_err(|e| MtlsError::ConfigFailed(format!("cluster http client: {e}")))
}

/// Build a default-header map carrying `Authorization: Bearer <token>`, or
/// `None` when no token is supplied.
fn bearer_default_headers(
    bearer: Option<&str>,
) -> Result<Option<reqwest::header::HeaderMap>, MtlsError> {
    let Some(token) = bearer else {
        return Ok(None);
    };
    let mut value = reqwest::header::HeaderValue::from_str(&format!("Bearer {token}"))
        .map_err(|e| MtlsError::ConfigFailed(format!("service token header: {e}")))?;
    value.set_sensitive(true);
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(reqwest::header::AUTHORIZATION, value);
    Ok(Some(headers))
}

/// Build a plain (non-mTLS) HTTP client that attaches `bearer` as a default
/// `Authorization: Bearer` header. Used for the registry replication client
/// when the cluster is running without mTLS.
pub fn build_bearer_http_client(bearer: Option<&str>) -> Result<reqwest::Client, MtlsError> {
    let mut builder = crate::http_client::builder();
    if let Some(headers) = bearer_default_headers(bearer)? {
        builder = builder.default_headers(headers);
    }
    builder
        .build()
        .map_err(|e| MtlsError::ConfigFailed(format!("bearer http client: {e}")))
}

/// Build a rustls `ClientConfig` for connecting to cluster peers.
///
/// The client presents `[node cert, node CA]` and verifies the server
/// against the pinned cluster CAs and the CRL (no hostname check — see
/// [`PinnedChainServerVerifier`]).
pub fn build_mtls_client_config(
    identity: &NodeIdentity,
    crl: CrlHandle,
) -> Result<Arc<ClientConfig>, MtlsError> {
    let trust = TrustSource::fixed(identity.trust.clone());
    client_config(identity, PinnedChainServerVerifier::new(trust, crl))
}

/// A client config presenting `identity` and verifying servers with
/// `verifier`.
fn client_config(
    identity: &NodeIdentity,
    verifier: PinnedChainServerVerifier,
) -> Result<Arc<ClientConfig>, MtlsError> {
    // Install the ring crypto provider (idempotent)
    let _ = crate::tls_provider::ring().install_default();

    let (chain, key) = identity_chain_and_key(identity)?;
    let config = crate::tls_provider::client_config_builder()
        .map_err(|e| MtlsError::ConfigFailed(e.to_string()))?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_client_auth_cert(chain, key)
        .map_err(|e| MtlsError::ConfigFailed(e.to_string()))?;

    Ok(Arc::new(config))
}

/// Build a `ClientConfig` that binds the connection to `expected_node_id`
/// (PKI3): in addition to the CA-pin and CRL checks, the peer's leaf must
/// carry the matching node-id URI SAN. Used by the Raft transport, which
/// knows which node it is dialling.
pub fn build_mtls_client_config_bound(
    identity: &NodeIdentity,
    crl: CrlHandle,
    expected_node_id: &str,
) -> Result<Arc<ClientConfig>, MtlsError> {
    let trust = TrustSource::fixed(identity.trust.clone());
    client_config(
        identity,
        PinnedChainServerVerifier::new_bound(trust, crl, expected_node_id.to_string()),
    )
}

/// Build a required-mTLS listener using this node's live credentials.
pub fn build_live_mtls_server_config(
    identity: &super::credentials::LiveNodeIdentity,
    crl: CrlHandle,
) -> Result<Arc<ServerConfig>, MtlsError> {
    let trust = TrustSource::Live(identity.clone());
    let mut config = (*server_config(&identity.snapshot(), trust, crl, true)?).clone();
    config.cert_resolver = Arc::new(identity.clone());
    Ok(Arc::new(config))
}

/// Build an optional-mTLS API or registry listener using live credentials.
pub fn build_live_api_server_config(
    identity: &super::credentials::LiveNodeIdentity,
    crl: CrlHandle,
) -> Result<Arc<ServerConfig>, MtlsError> {
    let trust = TrustSource::Live(identity.clone());
    let mut config = (*server_config(&identity.snapshot(), trust, crl, false)?).clone();
    config.cert_resolver = Arc::new(identity.clone());
    Ok(Arc::new(config))
}

/// Build a cluster client using live credentials and optional peer-node binding.
pub fn build_live_mtls_client_config(
    identity: &super::credentials::LiveNodeIdentity,
    crl: CrlHandle,
    expected_node_id: Option<&str>,
) -> Result<Arc<ClientConfig>, MtlsError> {
    let trust = TrustSource::Live(identity.clone());
    let verifier = match expected_node_id {
        Some(node) => PinnedChainServerVerifier::new_bound(trust, crl, node.to_string()),
        None => PinnedChainServerVerifier::new(trust, crl),
    };
    let initial = client_config(&identity.snapshot(), verifier)?;
    let mut config = (*initial).clone();
    config.client_auth_cert_resolver = Arc::new(identity.clone());
    // A resumed session can retain an earlier client identity. Every reconnect
    // must select the current leaf and re-check the peer against the live CRL.
    config.resumption = rustls::client::Resumption::disabled();
    Ok(Arc::new(config))
}

/// Build an internal HTTPS client using live credentials and an optional service token.
pub fn build_live_cluster_http_client(
    identity: &super::credentials::LiveNodeIdentity,
    crl: CrlHandle,
    bearer: Option<&str>,
) -> Result<reqwest::Client, MtlsError> {
    let tls = (*build_live_mtls_client_config(identity, crl, None)?).clone();
    cluster_http_client(tls, bearer)
}

/// [`build_live_cluster_http_client`] bound to `expected_node_id` (PKI3):
/// the peer's leaf must carry that node's node-id URI SAN, so a call that
/// knows which node it dials can't be answered by another node of the same
/// cluster.
pub fn build_live_cluster_http_client_bound(
    identity: &super::credentials::LiveNodeIdentity,
    crl: CrlHandle,
    bearer: Option<&str>,
    expected_node_id: &str,
) -> Result<reqwest::Client, MtlsError> {
    let tls = (*build_live_mtls_client_config(identity, crl, Some(expected_node_id))?).clone();
    cluster_http_client(tls, bearer)
}

/// The certificate chain this node presents, plus its private key.
pub(super) fn identity_chain_and_key(
    identity: &NodeIdentity,
) -> Result<(Vec<CertificateDer<'static>>, PrivateKeyDer<'static>), MtlsError> {
    let chain = vec![
        CertificateDer::from(identity.certificate_der.clone()),
        CertificateDer::from(identity.node_ca_der.clone()),
    ];
    let key = PrivateKeyDer::try_from(identity.private_key_der.clone())
        .map_err(|e| MtlsError::InvalidKey(e.to_string()))?;
    Ok((chain, key))
}

/// Build a server-auth-only TLS config (for join flow before mTLS is established).
///
/// The connecting node verifies the server's certificate against the Root CA
/// but does not present a client certificate (it doesn't have one yet).
pub fn build_server_auth_only_client_config(
    root_ca_der: &[u8],
) -> Result<Arc<ClientConfig>, MtlsError> {
    let _ = crate::tls_provider::ring().install_default();

    let mut root_store = RootCertStore::empty();
    root_store
        .add(CertificateDer::from(root_ca_der.to_vec()))
        .map_err(|e| MtlsError::InvalidCert(format!("root CA: {e}")))?;

    let config = crate::tls_provider::client_config_builder()
        .map_err(|e| MtlsError::ConfigFailed(e.to_string()))?
        .with_root_certificates(root_store)
        .with_no_client_auth();

    Ok(Arc::new(config))
}

/// HMAC-SHA256 authentication for gossip UDP messages.
///
/// Since UDP can't use TLS, we authenticate gossip messages with a
/// shared HMAC key derived from the cluster's master secret.
pub mod gossip_hmac {
    use ring::hmac;

    /// Derive the shared gossip HMAC key from the cluster master secret.
    ///
    /// Every node loads the same 32-byte master key (`master.key`, Stage 3a),
    /// so they all derive the same HMAC key deterministically. This
    /// authenticates gossip datagrams (proving the sender holds the cluster
    /// secret) but provides no confidentiality. The master key is secret, so
    /// this is a genuine shared secret — unlike the earlier root-CA derivation,
    /// where the CA cert is public.
    pub fn derive_gossip_key(ikm: &[u8; 32]) -> hmac::Key {
        let salt = ring::hkdf::Salt::new(ring::hkdf::HKDF_SHA256, b"reliaburger-gossip-hmac-v1");
        let prk = salt.extract(ikm);

        let mut key_bytes = [0u8; 32];
        let info = [b"gossip-hmac" as &[u8]];
        // HKDF-SHA256 expands to at most 255 * 32 bytes, and `fill` gets the
        // 32 that `HkdfLen` declares, so neither call can fail.
        let okm = prk.expand(&info, HkdfLen).expect("HKDF expand");
        okm.fill(&mut key_bytes).expect("HKDF fill");

        hmac::Key::new(hmac::HMAC_SHA256, &key_bytes)
    }

    struct HkdfLen;
    impl ring::hkdf::KeyType for HkdfLen {
        fn len(&self) -> usize {
            32
        }
    }

    /// Sign a gossip message payload.
    pub fn sign(key: &hmac::Key, payload: &[u8]) -> Vec<u8> {
        let tag = hmac::sign(key, payload);
        tag.as_ref().to_vec()
    }

    /// Verify a gossip message's HMAC tag.
    pub fn verify(key: &hmac::Key, payload: &[u8], tag: &[u8]) -> bool {
        hmac::verify(key, payload, tag).is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sesame::ca::{self, CaHierarchy};
    use crate::sesame::types::{CrlEntry, SerialNumber};
    use std::time::SystemTime;

    fn test_hierarchy(cluster: &str) -> CaHierarchy {
        ca::generate_ca_hierarchy(cluster, b"ikm").unwrap()
    }

    fn identity_from(hierarchy: &CaHierarchy, node_id: &str, serial: u64) -> NodeIdentity {
        let (cert_der, key_der, serial) = ca::issue_node_cert(
            node_id,
            SerialNumber(serial),
            &hierarchy.node.signing_keypair,
            &hierarchy.node.certificate_params,
        )
        .unwrap();
        let now = SystemTime::now();
        NodeIdentity {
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
            not_after: now + std::time::Duration::from_secs(365 * 24 * 3600),
        }
    }

    /// A client identity whose leaf is a **workload** certificate (issued by
    /// the Workload CA, with ClientAuth EKU) presenting `[wl-leaf, workload-ca]`.
    /// It chains to the same Root as node certs — the trap PKI2 guards against.
    fn workload_client_identity(hierarchy: &CaHierarchy) -> NodeIdentity {
        let (cert_der, key_der, serial) = ca::issue_end_entity_cert(
            "spiffe-workload",
            SerialNumber(99),
            std::time::Duration::from_secs(3600),
            &[],
            &[
                rcgen::ExtendedKeyUsagePurpose::ClientAuth,
                rcgen::ExtendedKeyUsagePurpose::ServerAuth,
            ],
            &hierarchy.workload.signing_keypair,
            &hierarchy.workload.certificate_params,
        )
        .unwrap();
        let now = SystemTime::now();
        NodeIdentity {
            node_id: "spiffe-workload".to_string(),
            certificate_der: cert_der,
            private_key_der: key_der,
            serial,
            ca_generation: 0,
            // Presents the Workload CA as its chain intermediate.
            trust: crate::sesame::trust::TrustSet::single(
                hierarchy.workload.ca.certificate_der.clone(),
                hierarchy.root.ca.certificate_der.clone(),
            ),
            node_ca_der: hierarchy.workload.ca.certificate_der.clone(),
            root_ca_der: hierarchy.root.ca.certificate_der.clone(),
            not_before: now,
            not_after: now + std::time::Duration::from_secs(3600),
        }
    }

    fn crl_with(serial: u64) -> Crl {
        Crl {
            retired_nodes: Default::default(),
            entries: vec![CrlEntry {
                serial: SerialNumber(serial),
                issuer: crate::sesame::types::CaRole::Node,
                revoked_at: SystemTime::now(),
                reason: "test revocation".to_string(),
                expires_at: None,
            }],
            version: 1,
            updated_at: SystemTime::now(),
        }
    }

    /// Run a full TLS handshake plus one round trip over an in-memory
    /// duplex pipe. Returns Ok(()) only if both sides complete.
    async fn try_handshake(
        server_config: Arc<ServerConfig>,
        client_config: Arc<ClientConfig>,
    ) -> Result<(), String> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let (client_io, server_io) = tokio::io::duplex(16 * 1024);
        let acceptor = tokio_rustls::TlsAcceptor::from(server_config);
        let connector = tokio_rustls::TlsConnector::from(client_config);
        // The pinned verifier ignores the name; WebPki-based configs in
        // these tests never get far enough to check it.
        let name = ServerName::try_from("peer.internal").unwrap();

        let server = async {
            let mut tls = acceptor
                .accept(server_io)
                .await
                .map_err(|e| e.to_string())?;
            let mut buf = [0u8; 4];
            tls.read_exact(&mut buf).await.map_err(|e| e.to_string())?;
            tls.write_all(b"pong").await.map_err(|e| e.to_string())?;
            tls.shutdown().await.ok();
            Ok::<(), String>(())
        };
        let client = async {
            let mut tls = connector
                .connect(name, client_io)
                .await
                .map_err(|e| e.to_string())?;
            tls.write_all(b"ping").await.map_err(|e| e.to_string())?;
            let mut buf = [0u8; 4];
            tls.read_exact(&mut buf).await.map_err(|e| e.to_string())?;
            Ok::<(), String>(())
        };

        let (s, c) = tokio::join!(server, client);
        s?;
        c?;
        Ok(())
    }

    #[tokio::test]
    async fn mtls_handshake_succeeds_between_two_issued_node_certs() {
        let hierarchy = test_hierarchy("test");
        let server_id = identity_from(&hierarchy, "node-01", 10);
        let client_id = identity_from(&hierarchy, "node-02", 11);

        let server = build_mtls_server_config(&server_id, CrlHandle::default()).unwrap();
        let client = build_mtls_client_config(&client_id, CrlHandle::default()).unwrap();

        try_handshake(server, client).await.unwrap();
    }

    #[tokio::test]
    async fn mtls_server_refuses_a_client_without_a_certificate() {
        let hierarchy = test_hierarchy("test");
        let server_id = identity_from(&hierarchy, "node-01", 10);
        let server = build_mtls_server_config(&server_id, CrlHandle::default()).unwrap();

        // A client that trusts the cluster CAs but presents no certificate.
        let verifier = Arc::new(PinnedChainServerVerifier::new(
            TrustSource::fixed(server_id.trust.clone()),
            CrlHandle::default(),
        ));
        let client = Arc::new(
            crate::tls_provider::client_config_builder()
                .unwrap()
                .dangerous()
                .with_custom_certificate_verifier(verifier)
                .with_no_client_auth(),
        );

        let err = try_handshake(server, client).await.unwrap_err();
        assert!(
            err.to_lowercase().contains("certificate"),
            "expected a certificate-required failure, got: {err}"
        );
    }

    #[tokio::test]
    async fn api_tls_accepts_a_trusted_client_without_a_node_certificate() {
        let hierarchy = test_hierarchy("test");
        let server_id = identity_from(&hierarchy, "node-01", 10);
        let server = build_api_server_config(&server_id, CrlHandle::default()).unwrap();

        // Relish and browsers authenticate above TLS with a bearer token or
        // cookie, so the API listener deliberately accepts an anonymous TLS
        // client that still pins the cluster CAs.
        let verifier = Arc::new(PinnedChainServerVerifier::new(
            TrustSource::fixed(server_id.trust.clone()),
            CrlHandle::default(),
        ));
        let client = Arc::new(
            crate::tls_provider::client_config_builder()
                .unwrap()
                .dangerous()
                .with_custom_certificate_verifier(verifier)
                .with_no_client_auth(),
        );

        try_handshake(server, client).await.unwrap();
    }

    #[tokio::test]
    async fn mtls_server_refuses_a_client_cert_from_a_foreign_ca() {
        let hierarchy = test_hierarchy("test");
        let foreign = test_hierarchy("intruder");
        let server_id = identity_from(&hierarchy, "node-01", 10);
        let mut client_id = identity_from(&foreign, "node-99", 10);
        // The intruder knows the real cluster's CA certs (they're public)
        // but its own cert is signed by a different Node CA.
        client_id.node_ca_der = foreign.node.ca.certificate_der.clone();
        client_id.root_ca_der = hierarchy.root.ca.certificate_der.clone();

        let server = build_mtls_server_config(&server_id, CrlHandle::default()).unwrap();
        let client = build_mtls_client_config(&client_id, CrlHandle::default()).unwrap();

        try_handshake(server, client).await.unwrap_err();
    }

    #[tokio::test]
    async fn mtls_server_refuses_a_workload_cert_presented_as_a_node() {
        // PKI2: a workload certificate chains to the same Root and carries
        // ClientAuth EKU. Pinning the client verifier to the Node CA (not the
        // Root) must reject it — a workload identity is not a node identity.
        let hierarchy = test_hierarchy("test");
        let server_id = identity_from(&hierarchy, "node-01", 10);
        let workload_id = workload_client_identity(&hierarchy);

        let server = build_mtls_server_config(&server_id, CrlHandle::default()).unwrap();
        let client = build_mtls_client_config(&workload_id, CrlHandle::default()).unwrap();

        try_handshake(server, client)
            .await
            .expect_err("a workload cert must not authenticate as a node");
    }

    #[tokio::test]
    async fn retired_node_identity_refuses_every_serial_and_allows_fresh_enrolment() {
        let hierarchy = test_hierarchy("retirement");
        let server_id = identity_from(&hierarchy, "leader", 10);
        let old_id = identity_from(&hierarchy, "retired-worker", 11);
        let renewed_id = identity_from(&hierarchy, "retired-worker", 12);
        let fresh_id = identity_from(&hierarchy, "replacement-worker", 13);
        let handle = CrlHandle::default();
        let server = build_mtls_server_config(&server_id, handle.clone()).unwrap();
        let client = build_mtls_client_config(&old_id, CrlHandle::default()).unwrap();
        try_handshake(server.clone(), client.clone()).await.unwrap();
        let mut json = serde_json::to_value(Crl::default()).unwrap();
        json["retired_nodes"] = serde_json::json!({
            "retired-worker": {
                "node_id": "retired-worker", "retired_by": "token:operator",
                "reason": "powered off for maintenance", "retired_at_unix_ms": 100,
                "released_placements": {"run1": 2}
            }
        });
        assert!(handle.retired_node_ids().is_empty());
        handle.update(serde_json::from_value(json).unwrap());
        assert_eq!(
            handle.retired_node_ids(),
            std::collections::BTreeSet::from(["retired-worker".to_string()])
        );
        assert!(
            try_handshake(server.clone(), client).await.is_err(),
            "the retired identity must stop authenticating even without a serial revocation"
        );
        let renewed = build_mtls_client_config(&renewed_id, CrlHandle::default()).unwrap();
        assert!(
            try_handshake(server.clone(), renewed).await.is_err(),
            "a different certificate serial must not revive the same identity"
        );
        let fresh = build_mtls_client_config(&fresh_id, CrlHandle::default()).unwrap();
        try_handshake(server, fresh).await.unwrap();
        let old_server = build_mtls_server_config(&old_id, CrlHandle::default()).unwrap();
        let informed_client = build_mtls_client_config(&fresh_id, handle).unwrap();
        assert!(
            try_handshake(old_server, informed_client).await.is_err(),
            "a retired server identity must be refused too"
        );
    }

    #[tokio::test]
    async fn mtls_server_refuses_a_revoked_client_cert() {
        let hierarchy = test_hierarchy("test");
        let server_id = identity_from(&hierarchy, "node-01", 10);
        let client_id = identity_from(&hierarchy, "node-02", 11);

        let server = build_mtls_server_config(&server_id, CrlHandle::new(crl_with(11))).unwrap();
        let client = build_mtls_client_config(&client_id, CrlHandle::default()).unwrap();

        let err = try_handshake(server, client).await.unwrap_err();
        assert!(
            err.to_lowercase().contains("revoked") || err.to_lowercase().contains("certificate"),
            "expected a revocation failure, got: {err}"
        );
    }

    #[tokio::test]
    async fn client_refuses_a_server_whose_cert_is_revoked() {
        let hierarchy = test_hierarchy("test");
        let server_id = identity_from(&hierarchy, "node-01", 10);
        let client_id = identity_from(&hierarchy, "node-02", 11);

        let server = build_mtls_server_config(&server_id, CrlHandle::default()).unwrap();
        let client = build_mtls_client_config(&client_id, CrlHandle::new(crl_with(10))).unwrap();

        try_handshake(server, client).await.unwrap_err();
    }

    #[tokio::test]
    async fn crl_updates_apply_to_new_handshakes_without_rebuilding_configs() {
        let hierarchy = test_hierarchy("test");
        let server_id = identity_from(&hierarchy, "node-01", 10);
        let client_id = identity_from(&hierarchy, "node-02", 11);

        let server_crl = CrlHandle::default();
        let server = build_mtls_server_config(&server_id, server_crl.clone()).unwrap();
        let client = build_mtls_client_config(&client_id, CrlHandle::default()).unwrap();

        // First handshake succeeds with an empty CRL.
        try_handshake(server.clone(), client.clone()).await.unwrap();

        // Revoke the client's serial through the shared handle — the same
        // ServerConfig must now refuse the same client.
        server_crl.update(crl_with(11));
        try_handshake(server, client).await.unwrap_err();
    }

    /// Handshake helper that binds the client to an expected node id (PKI3).
    async fn try_handshake_bound(
        server_id: &NodeIdentity,
        client_id: &NodeIdentity,
        expected_node_id: &str,
    ) -> Result<(), String> {
        let server = build_mtls_server_config(server_id, CrlHandle::default()).unwrap();
        let client =
            build_mtls_client_config_bound(client_id, CrlHandle::default(), expected_node_id)
                .unwrap();
        try_handshake(server, client).await
    }

    #[tokio::test]
    async fn bound_verifier_accepts_the_expected_node_id() {
        // PKI3: the server is node-01; the client dials expecting node-01.
        let hierarchy = test_hierarchy("test");
        let server_id = identity_from(&hierarchy, "node-01", 10);
        let client_id = identity_from(&hierarchy, "node-02", 11);
        try_handshake_bound(&server_id, &client_id, "node-01")
            .await
            .expect("matching node id should pass");
    }

    #[tokio::test]
    async fn bound_verifier_rejects_a_valid_cert_for_the_wrong_node() {
        // PKI3: node-99 holds a perfectly valid Node-CA cert, but a client that
        // meant to reach node-01 must refuse it — one compromised node cannot
        // impersonate another just by presenting its own valid cert.
        let hierarchy = test_hierarchy("test");
        let wrong_server = identity_from(&hierarchy, "node-99", 12);
        let client_id = identity_from(&hierarchy, "node-02", 11);
        let err = try_handshake_bound(&wrong_server, &client_id, "node-01")
            .await
            .expect_err("a valid cert for the wrong node must be rejected");
        assert!(
            err.to_lowercase().contains("certificate") || err.to_lowercase().contains("node-id"),
            "expected a node-id binding failure, got: {err}"
        );
    }

    #[tokio::test]
    async fn bound_verifier_rejects_a_leaf_without_a_node_id_san() {
        // A node cert without a node-id URI SAN fails the
        // binding check: absence is treated as mismatch under the bound mode.
        let hierarchy = test_hierarchy("test");
        let mut server_id = identity_from(&hierarchy, "node-01", 10);
        // Re-issue the server leaf without the node-id URI SAN.
        let (cert_der, key_der, serial) = ca::issue_end_entity_cert(
            "node-01",
            SerialNumber(20),
            std::time::Duration::from_secs(3600),
            &[],
            &[
                rcgen::ExtendedKeyUsagePurpose::ServerAuth,
                rcgen::ExtendedKeyUsagePurpose::ClientAuth,
            ],
            &hierarchy.node.signing_keypair,
            &hierarchy.node.certificate_params,
        )
        .unwrap();
        server_id.certificate_der = cert_der;
        server_id.private_key_der = key_der;
        server_id.serial = serial;
        let client_id = identity_from(&hierarchy, "node-02", 11);

        try_handshake_bound(&server_id, &client_id, "node-01")
            .await
            .expect_err("a leaf without a node-id SAN must be rejected under binding");
    }

    #[test]
    fn build_server_auth_only_config_succeeds() {
        let hierarchy = test_hierarchy("test");
        let _config =
            build_server_auth_only_client_config(&hierarchy.root.ca.certificate_der).unwrap();
    }

    #[test]
    fn gossip_hmac_verifies_a_tag_it_signed() {
        let key = gossip_hmac::derive_gossip_key(&[7u8; 32]);
        let payload = b"gossip ping message";
        let tag = gossip_hmac::sign(&key, payload);
        assert!(gossip_hmac::verify(&key, payload, &tag));
    }

    #[test]
    fn gossip_hmac_rejects_a_tampered_payload() {
        let key = gossip_hmac::derive_gossip_key(&[7u8; 32]);
        let tag = gossip_hmac::sign(&key, b"original message");
        assert!(!gossip_hmac::verify(&key, b"tampered message", &tag));
    }

    #[test]
    fn derive_gossip_key_yields_different_keys_for_different_ikm() {
        let key_a = gossip_hmac::derive_gossip_key(&[1u8; 32]);
        let key_b = gossip_hmac::derive_gossip_key(&[2u8; 32]);
        let payload = b"message from cluster A";
        let tag = gossip_hmac::sign(&key_a, payload);
        // A key derived from a different master secret must not verify A's tag.
        assert!(!gossip_hmac::verify(&key_b, payload, &tag));
    }

    #[test]
    fn derive_gossip_key_yields_same_key_for_same_ikm() {
        let key1 = gossip_hmac::derive_gossip_key(&[9u8; 32]);
        let key2 = gossip_hmac::derive_gossip_key(&[9u8; 32]);
        let tag = gossip_hmac::sign(&key1, b"test");
        // Same master secret → same key → cross-verifies.
        assert!(gossip_hmac::verify(&key2, b"test", &tag));
    }

    #[test]
    fn bearer_headers_are_present_and_sensitive_when_a_token_is_given() {
        let headers = bearer_default_headers(Some("s3cr3t")).unwrap().unwrap();
        let value = headers.get(reqwest::header::AUTHORIZATION).unwrap();
        assert_eq!(value.to_str().unwrap(), "Bearer s3cr3t");
        // Marked sensitive so it is redacted from logs (M2).
        assert!(value.is_sensitive());
    }

    #[test]
    fn no_bearer_headers_without_a_token() {
        assert!(bearer_default_headers(None).unwrap().is_none());
    }
}
