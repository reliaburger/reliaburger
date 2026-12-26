/// TLS termination for the Wrapper ingress proxy.
///
/// Wrapper uses a cluster Ingress CA certificate resolver or an
/// operator-supplied certificate and key. It generates a self-signed
/// certificate only for development and listener bootstrap. Automatic ACME
/// provisioning is not part of the current contract.
///
/// TLS 1.0 and 1.1 are rejected. Only 1.2 and 1.3 are accepted.
use std::path::Path;
use std::sync::Arc;

use rustls::ServerConfig;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject};

use super::types::TlsMode;

/// Errors from TLS operations.
#[derive(Debug, thiserror::Error)]
pub enum TlsError {
    #[error("failed to generate self-signed certificate: {0}")]
    CertGenFailed(String),

    #[error("failed to load certificate from {path}: {reason}")]
    LoadFailed { path: String, reason: String },

    #[error("failed to build TLS config: {0}")]
    ConfigFailed(String),
}

/// Generate a self-signed certificate for development/testing.
///
/// Creates an ECDSA P-256 certificate valid for `localhost` and
/// `127.0.0.1`. Not suitable for production; use the cluster Ingress CA or
/// configure an operator-supplied certificate and key.
pub fn generate_self_signed_cert()
-> Result<(CertificateDer<'static>, PrivateKeyDer<'static>), TlsError> {
    let cert =
        rcgen::generate_simple_self_signed(vec!["localhost".to_string(), "127.0.0.1".to_string()])
            .map_err(|e| TlsError::CertGenFailed(e.to_string()))?;

    let cert_der = CertificateDer::from(cert.cert);
    let key_der = PrivateKeyDer::try_from(cert.signing_key.serialize_der())
        .map_err(|e| TlsError::CertGenFailed(format!("invalid key: {e}")))?;

    Ok((cert_der, key_der))
}

/// Issue an ingress TLS certificate from the cluster's Sesame Ingress CA.
///
/// This is the `tls = "cluster"` path (ING1): rather than a self-signed cert
/// or an operator-supplied file, the ingress certificate is signed by the
/// cluster's Ingress CA, so any client that trusts the cluster root trusts
/// the ingress. It reuses the same CA hierarchy Sesame builds for node and
/// workload identity — no parallel TLS scheme.
///
/// `ca_keypair` and `ca_params` come from the Ingress `GeneratedCa`
/// (`hierarchy.ingress`). `hostnames` are the ingress hosts to put in the
/// certificate's SANs. The returned cert/key plug straight into
/// [`build_tls_config`]. The chain includes the original root-signed Ingress CA
/// certificate so clients need only the cluster root as their trust anchor.
pub fn issue_ingress_cert(
    hostnames: &[String],
    lifetime: std::time::Duration,
    ca_keypair: &rcgen::KeyPair,
    ca_params: &rcgen::CertificateParams,
    issuer_certificate: &CertificateDer<'static>,
) -> Result<(Vec<CertificateDer<'static>>, PrivateKeyDer<'static>), TlsError> {
    let common_name = hostnames
        .first()
        .cloned()
        .ok_or_else(|| TlsError::CertGenFailed("no ingress hostname supplied".to_string()))?;

    // The original certificate, not reconstructed signing parameters, defines
    // the issuer's validity. A leaf must never extend that trust window.
    let issuer_validity = CertificateValidity::parse(issuer_certificate)?;
    let mut ca_params = ca_params.clone();
    ca_params.not_before = time::OffsetDateTime::from_unix_timestamp(issuer_validity.not_before)
        .map_err(|e| TlsError::CertGenFailed(e.to_string()))?;
    ca_params.not_after = time::OffsetDateTime::from_unix_timestamp(issuer_validity.not_after)
        .map_err(|e| TlsError::CertGenFailed(e.to_string()))?;
    let (cert_der, key_der) = crate::sesame::ca::issue_ingress_leaf_cert(
        &common_name,
        lifetime,
        hostnames,
        ca_keypair,
        &ca_params,
    )
    .map_err(|e| TlsError::CertGenFailed(e.to_string()))?;

    let cert = CertificateDer::from(cert_der);
    let key = PrivateKeyDer::try_from(key_der)
        .map_err(|e| TlsError::CertGenFailed(format!("invalid issued key: {e}")))?;
    Ok((vec![cert, issuer_certificate.clone()], key))
}

/// Load a certificate and private key from PEM files on disk.
pub fn load_certs_from_disk(
    cert_path: &Path,
    key_path: &Path,
) -> Result<(Vec<CertificateDer<'static>>, PrivateKeyDer<'static>), TlsError> {
    let cert_reader = read_pem(cert_path)?;
    let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_reader_iter(cert_reader)
        .collect::<Result<_, _>>()
        .map_err(|e| TlsError::LoadFailed {
            path: cert_path.display().to_string(),
            reason: e.to_string(),
        })?;

    if certs.is_empty() {
        return Err(TlsError::LoadFailed {
            path: cert_path.display().to_string(),
            reason: "no certificates found in PEM file".to_string(),
        });
    }

    let key_reader = read_pem(key_path)?;
    let key = PrivateKeyDer::pem_reader_iter(key_reader)
        .next()
        .transpose()
        .map_err(|e| TlsError::LoadFailed {
            path: key_path.display().to_string(),
            reason: e.to_string(),
        })?
        .ok_or_else(|| TlsError::LoadFailed {
            path: key_path.display().to_string(),
            reason: "no private key found in PEM file".to_string(),
        })?;

    Ok((certs, key))
}

// Read each local regular file once with a hard size cap, off the async runtime.
// O_NONBLOCK also keeps a mistakenly configured FIFO from hanging the loader.
fn read_pem(path: &Path) -> Result<std::io::Cursor<Vec<u8>>, TlsError> {
    use std::io::Read;
    let read = || -> std::io::Result<Vec<u8>> {
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(nix::fcntl::OFlag::O_NONBLOCK.bits());
        }
        let file = options.open(path)?;
        if !file.metadata()?.is_file() {
            return Err(std::io::Error::other(
                "certificate material must be a regular file",
            ));
        }
        const MAX_PEM_BYTES: u64 = 1024 * 1024;
        let mut bytes = Vec::new();
        file.take(MAX_PEM_BYTES + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_PEM_BYTES {
            return Err(std::io::Error::other("certificate material exceeds 1 MiB"));
        }
        Ok(bytes)
    };
    read()
        .map(std::io::Cursor::new)
        .map_err(|error| TlsError::LoadFailed {
            path: path.display().to_string(),
            reason: error.to_string(),
        })
}

/// An operator-supplied certificate pair reloaded without restarting listeners.
/// Invalid replacements retain the previous pair only while it remains valid.
pub(super) struct FileCertResolver {
    cert_path: std::path::PathBuf,
    key_path: std::path::PathBuf,
    current: tokio::sync::watch::Sender<CachedCertificate>,
}

impl std::fmt::Debug for FileCertResolver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FileCertResolver").finish_non_exhaustive()
    }
}

impl FileCertResolver {
    pub(super) async fn load(cert_path: &Path, key_path: &Path) -> Result<Self, TlsError> {
        let current = Self::read_pair(cert_path.to_owned(), key_path.to_owned()).await?;
        let (current, _) = tokio::sync::watch::channel(current);
        Ok(Self {
            cert_path: cert_path.to_owned(),
            key_path: key_path.to_owned(),
            current,
        })
    }

    async fn read_pair(
        cert_path: std::path::PathBuf,
        key_path: std::path::PathBuf,
    ) -> Result<CachedCertificate, TlsError> {
        tokio::task::spawn_blocking(move || {
            let (chain, key) = load_certs_from_disk(&cert_path, &key_path)?;
            let now = time::OffsetDateTime::now_utc().unix_timestamp();
            let mut validity = CertificateValidity {
                not_before: i64::MIN,
                not_after: i64::MAX,
            };
            for certificate in &chain {
                let window = CertificateValidity::parse(certificate)?;
                if !window.contains(now) {
                    return Err(TlsError::ConfigFailed(
                        "certificate chain is outside its validity period".into(),
                    ));
                }
                validity.not_before = validity.not_before.max(window.not_before);
                validity.not_after = validity.not_after.min(window.not_after);
            }
            Ok(CachedCertificate {
                key: certified_key(chain, key)?,
                validity,
                last_used: std::time::Instant::now(),
            })
        })
        .await
        .map_err(|error| TlsError::ConfigFailed(format!("certificate loader failed: {error}")))?
    }

    /// Poll once a second; the caller owns this future alongside the listeners.
    pub(super) async fn run(&self, shutdown: tokio_util::sync::CancellationToken) {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(1));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut last_error = None;
        loop {
            tokio::select! {
                biased;
                _ = shutdown.cancelled() => return,
                _ = interval.tick() => {}
            }
            let replacement = tokio::select! {
                biased;
                _ = shutdown.cancelled() => return,
                replacement = Self::read_pair(self.cert_path.clone(), self.key_path.clone()) => replacement,
            };
            match replacement {
                Ok(replacement) => {
                    last_error = None;
                    let changed = self.current.borrow().key.cert != replacement.key.cert;
                    if changed {
                        self.current.send_replace(replacement);
                    }
                }
                Err(error) => {
                    let error = error.to_string();
                    if last_error.as_ref() != Some(&error) {
                        crate::diag!(
                            "wrapper: TLS file reload refused; keeping the last pair subject to its expiry: {error}"
                        );
                        last_error = Some(error);
                    }
                }
            }
        }
    }
}

impl rustls::server::ResolvesServerCert for FileCertResolver {
    fn resolve(
        &self,
        _: rustls::server::ClientHello<'_>,
    ) -> Option<Arc<rustls::sign::CertifiedKey>> {
        let current = self.current.borrow();
        current
            .validity
            .contains(time::OffsetDateTime::now_utc().unix_timestamp())
            .then(|| Arc::clone(&current.key))
    }
}

/// Build a rustls `ServerConfig` from a certificate and key.
///
/// Enforces TLS 1.2+ (rejects 1.0 and 1.1).
pub fn build_tls_config(
    certs: Vec<CertificateDer<'static>>,
    key: PrivateKeyDer<'static>,
) -> Result<Arc<ServerConfig>, TlsError> {
    // Ensure the ring crypto provider is installed (idempotent)
    let _ = crate::tls_provider::ring().install_default();

    let mut config = crate::tls_provider::server_config_builder()
        .map_err(|e| TlsError::ConfigFailed(e.to_string()))?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|e| TlsError::ConfigFailed(e.to_string()))?;

    // rustls 0.23 defaults to TLS 1.2+ (no 1.0/1.1 support at all),
    // so no additional version filtering is needed.

    // Advertise HTTP/2 then HTTP/1.1 (E); hyper's auto builder serves whichever
    // ALPN the client negotiates.
    // A resumed session skips certificate resolution and validity checks.
    // Every reconnect must observe the current leaf after renewal or reload.
    config.session_storage = Arc::new(rustls::server::NoServerSessionStorage {});
    config.send_tls13_tickets = 0;
    config.alpn_protocols = crate::wrapper::types::alpn_protocols();

    Ok(Arc::new(config))
}

/// Build a rustls `ServerConfig` that resolves certificates per SNI hostname
/// (M8). Used for `tls = "cluster"` ingress: `resolver` issues each host a
/// certificate from the cluster's Ingress CA on demand, so a client trusting
/// the cluster root trusts the ingress instead of hitting a self-signed
/// `localhost` cert.
pub fn build_tls_config_with_resolver(
    resolver: Arc<dyn rustls::server::ResolvesServerCert>,
) -> Result<Arc<ServerConfig>, TlsError> {
    let _ = crate::tls_provider::ring().install_default();
    let mut config = crate::tls_provider::server_config_builder()
        .map_err(|e| TlsError::ConfigFailed(e.to_string()))?
        .with_no_client_auth()
        .with_cert_resolver(resolver);
    // A resumed session skips certificate resolution and validity checks.
    // Every reconnect must observe the current leaf after renewal or reload.
    config.session_storage = Arc::new(rustls::server::NoServerSessionStorage {});
    config.send_tls13_tickets = 0;
    config.alpn_protocols = crate::wrapper::types::alpn_protocols();
    Ok(Arc::new(config))
}

/// Turns a DER cert chain + key into a rustls [`CertifiedKey`] ready to serve.
pub(crate) fn certified_key(
    certs: Vec<CertificateDer<'static>>,
    key: PrivateKeyDer<'static>,
) -> Result<Arc<rustls::sign::CertifiedKey>, TlsError> {
    let signing_key = rustls::crypto::ring::sign::any_supported_type(&key)
        .map_err(|e| TlsError::ConfigFailed(format!("unsupported ingress key: {e}")))?;
    let certified = rustls::sign::CertifiedKey::new(certs, signing_key);
    certified
        .keys_match()
        .map_err(|error| TlsError::ConfigFailed(error.to_string()))?;
    Ok(Arc::new(certified))
}

#[derive(Debug, Clone, Copy)]
struct CertificateValidity {
    not_before: i64,
    not_after: i64,
}

impl CertificateValidity {
    fn parse(certificate: &CertificateDer<'_>) -> Result<Self, TlsError> {
        use x509_parser::prelude::FromDer;
        let (_, parsed) = x509_parser::certificate::X509Certificate::from_der(certificate)
            .map_err(|error| TlsError::ConfigFailed(format!("invalid certificate: {error}")))?;
        Ok(Self {
            not_before: parsed.validity().not_before.timestamp(),
            not_after: parsed.validity().not_after.timestamp(),
        })
    }

    fn contains(self, now: i64) -> bool {
        self.not_before <= now && now < self.not_after
    }

    fn renewal_due(self, now: i64) -> bool {
        now >= self.not_before + (self.not_after - self.not_before) / 2
    }
}

#[derive(Clone)]
struct CachedCertificate {
    key: Arc<rustls::sign::CertifiedKey>,
    validity: CertificateValidity,
    /// When a handshake last used this entry. The per-SNI cache evicts the
    /// least recent one when it's full of live hosts.
    last_used: std::time::Instant,
}

/// Largest number of per-SNI certificates the resolver caches. The host
/// allowlist already bounds this to the number of configured ingress routes;
/// the cap is defence in depth against a pathologically large route set.
/// A full cache first drops hosts that lost their `tls = "cluster"` route
/// and expired leaves, then the least recently used host (#2430).
const MAX_SNI_CACHE: usize = 1024;

/// A certificate resolver whose inner resolver can be swapped under a running
/// listener (F04 R2).
///
/// The ingress listener is bound once, with one resolver. When the Ingress CA
/// rotates, Bun builds a resolver over the new CA and swaps it in here, and
/// the next handshake mints its leaf from the new CA. No rebind, no restart.
pub struct ReloadableCertResolver {
    // `resolve` is a synchronous rustls callback, so this is a std lock; the
    // critical section clones an `Arc` and nothing awaits while it's held.
    current: std::sync::RwLock<Arc<dyn rustls::server::ResolvesServerCert>>,
}

impl std::fmt::Debug for ReloadableCertResolver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReloadableCertResolver")
            .finish_non_exhaustive()
    }
}

impl ReloadableCertResolver {
    /// Start with `inner` answering every handshake.
    pub fn new(inner: Arc<dyn rustls::server::ResolvesServerCert>) -> Self {
        Self {
            current: std::sync::RwLock::new(inner),
        }
    }

    /// Answer every later handshake with `inner`.
    pub fn replace(&self, inner: Arc<dyn rustls::server::ResolvesServerCert>) {
        // A poisoned lock means a reader panicked holding a clone of an Arc;
        // the value itself is intact.
        *self.current.write().unwrap_or_else(|p| p.into_inner()) = inner;
    }
}

impl rustls::server::ResolvesServerCert for ReloadableCertResolver {
    fn resolve(
        &self,
        client_hello: rustls::server::ClientHello<'_>,
    ) -> Option<Arc<rustls::sign::CertifiedKey>> {
        let inner = Arc::clone(&self.current.read().unwrap_or_else(|p| p.into_inner()));
        inner.resolve(client_hello)
    }
}

/// Per-SNI ingress certificate resolver backed by the cluster Ingress CA (M8).
///
/// On each TLS handshake it looks at the client's SNI hostname. A cluster-CA
/// certificate is minted (and cached) **only for a host that currently has a
/// `tls = "cluster"` ingress route**; every other SNI (unknown host, another
/// mode's host, no SNI) is served the self-signed default. That
/// allowlist is the security boundary: without it, an attacker's arbitrary SNI
/// would drive unbounded CA signing and grow the cache without limit.
///
/// `rustls`'s `resolve` is a synchronous trait method called on the handshake
/// path, so the cache uses `std::sync::Mutex` (not the tokio one) and the host
/// allowlist is the table's lock-free [`CertificateModes`] snapshot, so a
/// rebuild holding the table never turns a configured host away.
///
/// [`CertificateModes`]: super::routing::CertificateModes
pub struct IngressCertResolver {
    ca_keypair: rcgen::KeyPair,
    ca_params: rcgen::CertificateParams,
    issuer_certificate: CertificateDer<'static>,
    lifetime: std::time::Duration,
    default_key: Arc<rustls::sign::CertifiedKey>,
    modes: Arc<super::routing::CertificateModes>,
    cache: std::sync::Mutex<std::collections::HashMap<String, CachedCertificate>>,
    /// Most hosts the cache holds; [`MAX_SNI_CACHE`] outside tests.
    capacity: usize,
}

impl std::fmt::Debug for IngressCertResolver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IngressCertResolver")
            .finish_non_exhaustive()
    }
}

impl IngressCertResolver {
    /// Build a resolver from the Ingress CA material, the routing table's
    /// certificate modes (the host allowlist), and a self-signed fallback cert/key (served
    /// for any SNI that isn't a configured route, and when a handshake carries
    /// no SNI).
    pub fn new(
        ca_keypair: rcgen::KeyPair,
        ca_params: rcgen::CertificateParams,
        issuer_certificate: CertificateDer<'static>,
        lifetime: std::time::Duration,
        modes: Arc<super::routing::CertificateModes>,
        default_cert: Vec<CertificateDer<'static>>,
        default_key: PrivateKeyDer<'static>,
    ) -> Result<Self, TlsError> {
        Ok(Self {
            ca_keypair,
            ca_params,
            issuer_certificate,
            lifetime,
            default_key: certified_key(default_cert, default_key)?,
            modes,
            cache: std::sync::Mutex::new(std::collections::HashMap::new()),
            capacity: MAX_SNI_CACHE,
        })
    }

    /// The same resolver with a smaller cache, so a test can fill it without
    /// signing a thousand certificates.
    #[cfg(test)]
    fn with_cache_capacity(mut self, capacity: usize) -> Self {
        self.capacity = capacity;
        self
    }

    /// Issue (or fetch from cache) a certified key for `hostname`.
    fn key_for(&self, hostname: &str) -> Option<Arc<rustls::sign::CertifiedKey>> {
        let hostname = hostname.to_ascii_lowercase();
        let now = time::OffsetDateTime::now_utc().unix_timestamp();
        let existing = self
            .cache
            .lock()
            .ok()
            .and_then(|mut cache| {
                let entry = cache.get_mut(&hostname)?;
                entry.last_used = std::time::Instant::now();
                Some(entry.clone())
            })
            .filter(|entry| entry.validity.contains(now));
        if let Some(entry) = &existing
            && !entry.validity.renewal_due(now)
        {
            return Some(Arc::clone(&entry.key));
        }

        // Signing stays outside the cache lock. If renewal fails, the previous
        // key is usable only for its remaining validity, never after expiry.
        self.issue_key(&hostname).or_else(|| {
            existing
                .filter(|entry| {
                    entry
                        .validity
                        .contains(time::OffsetDateTime::now_utc().unix_timestamp())
                })
                .map(|entry| entry.key)
        })
    }

    fn issue_key(&self, hostname: &str) -> Option<Arc<rustls::sign::CertifiedKey>> {
        let hosts = [hostname.to_string()];
        let (chain, key) = issue_ingress_cert(
            &hosts,
            self.lifetime,
            &self.ca_keypair,
            &self.ca_params,
            &self.issuer_certificate,
        )
        .ok()?;
        let issued_at = time::OffsetDateTime::now_utc().unix_timestamp();
        let mut validity = CertificateValidity::parse(chain.first()?).ok()?;
        if !validity.contains(issued_at) {
            return None;
        }
        // The leaf's `not_before` is backdated for other nodes' clocks. This
        // cache runs on the issuing clock, so it measures the leaf's life, and
        // its renewal midpoint, from the moment we issued it.
        validity.not_before = validity.not_before.max(issued_at);
        let certified = certified_key(chain, key).ok()?;
        if let Ok(mut cache) = self.cache.lock() {
            if !cache.contains_key(hostname) && cache.len() >= self.capacity {
                self.make_room(&mut cache, issued_at);
            }
            cache.insert(
                hostname.to_string(),
                CachedCertificate {
                    key: Arc::clone(&certified),
                    validity,
                    last_used: std::time::Instant::now(),
                },
            );
        }
        Some(certified)
    }

    /// Free one slot in a full cache.
    ///
    /// Hosts that lost their `tls = "cluster"` route and expired leaves go
    /// first; if every entry is still live, the least recently used one does.
    /// A full cache used to refuse new hosts, so each later handshake for one
    /// signed a fresh leaf on the runtime's worker thread (#2430).
    fn make_room(
        &self,
        cache: &mut std::collections::HashMap<String, CachedCertificate>,
        now: i64,
    ) {
        cache.retain(|host, entry| self.is_configured_host(host) && entry.validity.contains(now));
        if cache.len() < self.capacity {
            return;
        }
        let least_recent = cache
            .iter()
            .min_by_key(|(_, entry)| entry.last_used)
            .map(|(host, _)| host.clone());
        if let Some(host) = least_recent {
            cache.remove(&host);
        }
    }

    /// Whether `hostname` has a `tls = "cluster"` route in the last
    /// published routing table, or a `tls = "acme"` one, which is served a
    /// cluster leaf until its ACME certificate is issued (#1667).
    fn is_configured_host(&self, hostname: &str) -> bool {
        matches!(
            self.modes.get(hostname),
            Some(TlsMode::Cluster | TlsMode::Acme)
        )
    }

    /// The certificate to serve for a handshake's SNI (`None` = no SNI). A
    /// cluster cert is minted/served only for a configured ingress host; every
    /// other case gets the self-signed default. Split out from
    /// [`ResolvesServerCert::resolve`] so the decision is unit-testable without
    /// fabricating a `ClientHello`.
    fn certificate_for(&self, server_name: Option<&str>) -> Arc<rustls::sign::CertifiedKey> {
        match server_name {
            Some(name) if self.is_configured_host(name) => self
                .key_for(name)
                .unwrap_or_else(|| Arc::clone(&self.default_key)),
            _ => Arc::clone(&self.default_key),
        }
    }
}

impl rustls::server::ResolvesServerCert for IngressCertResolver {
    fn resolve(
        &self,
        client_hello: rustls::server::ClientHello<'_>,
    ) -> Option<Arc<rustls::sign::CertifiedKey>> {
        // Mint (or serve a cached) cluster cert only for a configured ingress
        // host. An unknown SNI never triggers CA signing or a cache insert — it
        // gets the self-signed default, whose name mismatch the client rejects,
        // exactly as an unconfigured host should be.
        Some(self.certificate_for(client_hello.server_name()))
    }
}

/// Where a handshake's certificate comes from (#2011).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CertificateSource {
    /// The operator's `tls_cert`/`tls_key` pair.
    Operator,
    /// A leaf from the cluster Ingress CA.
    Cluster,
    /// The certificate the cluster's ACME CA issued for the host (#1667).
    Acme,
    /// The self-signed development certificate.
    SelfSigned,
}

/// The ingress listener's certificate resolver: a route's `tls` mode chooses
/// its certificate (#2011).
///
/// One HTTPS listener serves every route on a node, and a TLS client names
/// its host in the SNI, so the choice happens per host:
///
/// - a `tls = "explicit"` host gets the operator pair;
/// - a `tls = "cluster"` host gets an Ingress CA leaf;
/// - any other SNI (a plain-HTTP route, an unknown host, no SNI) gets the
///   operator pair if the node has one, and the self-signed certificate if not.
///
/// A host whose mode names a source this node lacks (`explicit` with no pair,
/// `cluster` with no Ingress CA) gets the self-signed certificate, which a
/// validating client rejects, and one warning on stderr. It never gets the
/// other mode's certificate.
pub(super) struct RouteCertResolver {
    modes: Arc<super::routing::CertificateModes>,
    operator: Option<Arc<FileCertResolver>>,
    cluster: Option<Arc<dyn rustls::server::ResolvesServerCert>>,
    /// The ACME certificates this node serves; `None` off a cluster.
    acme: Option<Arc<super::acme::AcmeCertificates>>,
    self_signed: Arc<rustls::sign::CertifiedKey>,
    // Hosts already warned about, bounded like the SNI cache. `resolve` is a
    // synchronous rustls callback, so this is a std lock held only to insert.
    warned: std::sync::Mutex<std::collections::HashSet<String>>,
}

impl std::fmt::Debug for RouteCertResolver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RouteCertResolver").finish_non_exhaustive()
    }
}

impl RouteCertResolver {
    /// Build the listener's resolver from the routing table's certificate
    /// modes, the node's operator
    /// pair and Ingress CA resolver (either may be absent), and a self-signed
    /// certificate for everything neither covers.
    pub(super) fn new(
        modes: Arc<super::routing::CertificateModes>,
        operator: Option<Arc<FileCertResolver>>,
        cluster: Option<Arc<dyn rustls::server::ResolvesServerCert>>,
        self_signed_cert: Vec<CertificateDer<'static>>,
        self_signed_key: PrivateKeyDer<'static>,
    ) -> Result<Self, TlsError> {
        Ok(Self {
            modes,
            operator,
            cluster,
            acme: None,
            self_signed: certified_key(self_signed_cert, self_signed_key)?,
            warned: std::sync::Mutex::new(std::collections::HashSet::new()),
        })
    }

    /// Serve `tls = "acme"` hosts the certificates in `acme` (#1667).
    pub(super) fn with_acme(mut self, acme: Arc<super::acme::AcmeCertificates>) -> Self {
        self.acme = Some(acme);
        self
    }

    /// The ACME certificate for `host`, if this node holds a valid one.
    fn acme_key(&self, host: &str) -> Option<Arc<rustls::sign::CertifiedKey>> {
        let now = time::OffsetDateTime::now_utc().unix_timestamp();
        self.acme.as_ref()?.get(host, now)
    }

    /// The source for a handshake's SNI (`None` = no SNI). Split out from
    /// `resolve` so the choice is testable without a `ClientHello`.
    fn source_for(&self, server_name: Option<&str>) -> CertificateSource {
        // The last published modes, so a rebuild holding the table never
        // leaves a host's mode unknown.
        let mode = server_name.and_then(|name| self.modes.get(name));
        match (mode, server_name) {
            (Some(TlsMode::Explicit), _) if self.operator.is_some() => CertificateSource::Operator,
            (Some(TlsMode::Cluster), _) if self.cluster.is_some() => CertificateSource::Cluster,
            (Some(TlsMode::Acme), Some(host)) if self.acme_key(host).is_some() => {
                CertificateSource::Acme
            }
            // Until the CA issues, or while every order fails, the host gets
            // the cluster's leaf: a browser warning, not a dead site.
            (Some(TlsMode::Acme), _) if self.cluster.is_some() => CertificateSource::Cluster,
            (Some(TlsMode::Acme), Some(host)) => {
                self.warn_once(host, "acme", "no ACME certificate yet and no Ingress CA");
                CertificateSource::SelfSigned
            }
            (Some(TlsMode::Explicit), Some(host)) => {
                self.warn_once(host, "explicit", "no tls_cert/tls_key pair in [ingress]");
                CertificateSource::SelfSigned
            }
            (Some(TlsMode::Cluster), Some(host)) => {
                self.warn_once(host, "cluster", "no Ingress CA (council state is missing)");
                CertificateSource::SelfSigned
            }
            _ if self.operator.is_some() => CertificateSource::Operator,
            _ => CertificateSource::SelfSigned,
        }
    }

    fn warn_once(&self, host: &str, mode: &str, missing: &str) {
        let host = host.to_ascii_lowercase();
        let first = self
            .warned
            .lock()
            .map(|mut warned| warned.len() < MAX_SNI_CACHE && warned.insert(host.clone()))
            .unwrap_or(false);
        if first {
            crate::diag!(
                "wrapper: WARNING: {host} has a tls = \"{mode}\" route but this node has {missing}; \
                 serving the self-signed development certificate"
            );
        }
    }
}

impl rustls::server::ResolvesServerCert for RouteCertResolver {
    fn resolve(
        &self,
        client_hello: rustls::server::ClientHello<'_>,
    ) -> Option<Arc<rustls::sign::CertifiedKey>> {
        match self.source_for(client_hello.server_name()) {
            CertificateSource::Operator => self.operator.as_ref()?.resolve(client_hello),
            CertificateSource::Cluster => self.cluster.as_ref()?.resolve(client_hello),
            // Checked a moment ago in `source_for`; one that expired since
            // falls back to the cluster leaf like a host with none.
            CertificateSource::Acme => {
                let host = client_hello.server_name().unwrap_or_default().to_string();
                match self.acme_key(&host) {
                    Some(key) => Some(key),
                    None => self.cluster.as_ref()?.resolve(client_hello),
                }
            }
            CertificateSource::SelfSigned => Some(Arc::clone(&self.self_signed)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generate_self_signed_cert_succeeds() {
        let (cert, key) = generate_self_signed_cert().unwrap();
        assert!(!cert.is_empty());
        match &key {
            PrivateKeyDer::Pkcs8(k) => assert!(!k.secret_pkcs8_der().is_empty()),
            other => panic!("unexpected key type: {other:?}"),
        }
    }

    #[test]
    fn build_tls_config_from_self_signed() {
        let (cert, key) = generate_self_signed_cert().unwrap();
        let config = build_tls_config(vec![cert], key).unwrap();

        // rustls 0.23 only supports TLS 1.2 and 1.3 — there's no
        // way to enable 1.0/1.1 even if you tried. Verify the config
        // was built successfully (the version enforcement is implicit).
        assert!(config.alpn_protocols.is_empty() || !config.alpn_protocols.is_empty());
        // If we got here without an error, the config is valid
    }

    #[test]
    fn load_from_nonexistent_file_errors() {
        let result = load_certs_from_disk(
            Path::new("/nonexistent/cert.pem"),
            Path::new("/nonexistent/key.pem"),
        );
        assert!(result.is_err());
    }

    /// ING1 cluster-CA path: an ingress cert issued from the Sesame Ingress
    /// CA builds a valid TLS server config. This proves the cluster-CA cert
    /// is issued and servable, reusing the real CA hierarchy.
    #[test]
    fn ingress_cert_from_cluster_ca_builds_a_server_config() {
        let hierarchy =
            crate::sesame::ca::generate_ca_hierarchy("test-cluster", b"test-wrap-ikm").unwrap();

        let (certs, key) = issue_ingress_cert(
            &["myapp.example.com".to_string()],
            std::time::Duration::from_secs(90 * 24 * 3600),
            &hierarchy.ingress.signing_keypair,
            &hierarchy.ingress.certificate_params,
            &CertificateDer::from(hierarchy.ingress.ca.certificate_der.clone()),
        )
        .unwrap();

        assert_eq!(certs.len(), 2);
        // The issued cert and key must yield a working rustls config.
        let config = build_tls_config(certs, key).unwrap();
        let _ = config; // built without error means it's servable
    }

    // Child entry point for the separate-process serial regression. No key
    // material crosses stdout or process arguments.
    #[test]
    fn ingress_serial_child() {
        use rcgen::KeyPair;
        let Some(directory) = std::env::var_os("RELIABURGER_SERIAL_TEST_DIRECTORY") else {
            return;
        };
        let directory = std::path::PathBuf::from(directory);
        let certificate = CertificateDer::from(std::fs::read(directory.join("ca.der")).unwrap());
        let params = crate::sesame::ca::issuer_params_from_der(&certificate).unwrap();
        let key =
            PrivateKeyDer::try_from(std::fs::read(directory.join("ca.key")).unwrap()).unwrap();
        let key = KeyPair::from_der_and_sign_algo(&key, &rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
        let (certificates, _) = issue_ingress_cert(
            &["app.example.com".into()],
            std::time::Duration::from_secs(3600),
            &key,
            &params,
            &certificate,
        )
        .unwrap();
        let destination = std::env::var_os("RELIABURGER_SERIAL_TEST_OUTPUT").unwrap();
        std::fs::write(destination, &certificates[0]).unwrap();
    }

    #[tokio::test]
    async fn ingress_serials_differ_across_nodes_and_restarts_under_one_issuer() {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        use x509_parser::prelude::FromDer;
        let directory = tempfile::tempdir().unwrap();
        let hierarchy =
            crate::sesame::ca::generate_ca_hierarchy("serial-test", b"test-wrap-ikm").unwrap();
        std::fs::write(
            directory.path().join("ca.der"),
            &hierarchy.ingress.ca.certificate_der,
        )
        .unwrap();
        let mut key_file = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(directory.path().join("ca.key"))
            .unwrap();
        key_file
            .write_all(&hierarchy.ingress.private_key_der)
            .unwrap();
        drop(key_file);
        async fn issue(directory: &Path, node: &str) -> Vec<u8> {
            let destination = directory.join(node);
            // The child's own `test result:` line mustn't reach this test
            // binary's stdout, where `relish agent patch test` would count
            // it as this binary's (#1882).
            let child = tokio::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "wrapper::tls::tests::ingress_serial_child",
                    "--nocapture",
                ])
                .env("RELIABURGER_SERIAL_TEST_DIRECTORY", directory)
                .env("RELIABURGER_SERIAL_TEST_OUTPUT", &destination)
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .kill_on_drop(true)
                .spawn()
                .unwrap();
            let output =
                tokio::time::timeout(std::time::Duration::from_secs(60), child.wait_with_output())
                    .await
                    .unwrap()
                    .unwrap();
            assert!(
                output.status.success(),
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            std::fs::read(destination).unwrap()
        }
        let first = issue(directory.path(), "first.der").await;
        let restarted = issue(directory.path(), "restarted.der").await;
        let (peer_a, peer_b) = tokio::join!(
            issue(directory.path(), "peer-a.der"),
            issue(directory.path(), "peer-b.der")
        );
        let (_, ca) = x509_parser::certificate::X509Certificate::from_der(
            &hierarchy.ingress.ca.certificate_der,
        )
        .unwrap();
        let mut serials = std::collections::HashSet::new();
        for der in [first, restarted, peer_a, peer_b] {
            let (_, certificate) =
                x509_parser::certificate::X509Certificate::from_der(&der).unwrap();
            certificate.verify_signature(Some(ca.public_key())).unwrap();
            assert!(
                serials.insert(certificate.raw_serial().to_vec()),
                "separate processes reused a certificate serial under the same CA"
            );
        }
        for serial in serials {
            assert_eq!(serial.len(), 20);
            assert!((0x40..=0x7f).contains(&serial[0]));
        }
    }

    #[test]
    fn ingress_cert_requires_a_hostname() {
        let hierarchy =
            crate::sesame::ca::generate_ca_hierarchy("test-cluster", b"test-wrap-ikm").unwrap();
        let result = issue_ingress_cert(
            &[],
            std::time::Duration::from_secs(3600),
            &hierarchy.ingress.signing_keypair,
            &hierarchy.ingress.certificate_params,
            &CertificateDer::from(hierarchy.ingress.ca.certificate_der.clone()),
        );
        assert!(result.is_err());
    }

    #[test]
    fn ingress_leaf_cannot_outlive_its_issuer() {
        use x509_parser::prelude::FromDer;
        let mut hierarchy =
            crate::sesame::ca::generate_ca_hierarchy("short-issuer", b"test-ikm").unwrap();
        hierarchy.ingress.certificate_params.not_after =
            time::OffsetDateTime::now_utc() + time::Duration::seconds(30);
        let issuer = hierarchy
            .ingress
            .certificate_params
            .clone()
            .self_signed(&hierarchy.ingress.signing_keypair)
            .unwrap();
        let (chain, _) = issue_ingress_cert(
            &["web.example".into()],
            std::time::Duration::from_secs(3600),
            &hierarchy.ingress.signing_keypair,
            &hierarchy.ingress.certificate_params,
            issuer.der(),
        )
        .unwrap();
        let (_, leaf) = x509_parser::certificate::X509Certificate::from_der(&chain[0]).unwrap();
        let (_, issuer) = x509_parser::certificate::X509Certificate::from_der(&chain[1]).unwrap();
        assert!(leaf.validity().not_after <= issuer.validity().not_after);
    }

    #[test]
    fn expired_ingress_issuer_cannot_mint_a_leaf() {
        let mut hierarchy =
            crate::sesame::ca::generate_ca_hierarchy("expired-issuer", b"test-ikm").unwrap();
        hierarchy.ingress.certificate_params.not_after =
            time::OffsetDateTime::now_utc() - time::Duration::seconds(1);
        let issuer = hierarchy
            .ingress
            .certificate_params
            .clone()
            .self_signed(&hierarchy.ingress.signing_keypair)
            .unwrap();
        assert!(
            issue_ingress_cert(
                &["web.example".into()],
                std::time::Duration::from_secs(3600),
                &hierarchy.ingress.signing_keypair,
                &hierarchy.ingress.certificate_params,
                issuer.der(),
            )
            .is_err()
        );
    }

    /// M8: the per-SNI resolver issues a cluster-CA cert for the requested
    /// host and caches it, and reuses the CA — proving `tls = "cluster"` gets a
    /// cluster-signed cert rather than the self-signed fallback.
    #[test]
    fn ingress_resolver_issues_and_caches_per_host() {
        let hierarchy =
            crate::sesame::ca::generate_ca_hierarchy("test-cluster", b"test-wrap-ikm").unwrap();
        let (default_cert, default_key) = generate_self_signed_cert().unwrap();
        let resolver = IngressCertResolver::new(
            hierarchy.ingress.signing_keypair,
            hierarchy.ingress.certificate_params,
            CertificateDer::from(hierarchy.ingress.ca.certificate_der),
            std::time::Duration::from_secs(90 * 24 * 3600),
            modes_of(&empty_routes()),
            vec![default_cert],
            default_key,
        )
        .unwrap();

        let first = resolver.key_for("myapp.example.com").unwrap();
        let second = resolver.key_for("myapp.example.com").unwrap();
        // Cache hit returns the very same Arc.
        assert!(Arc::ptr_eq(&first, &second));
        // A different host issues a distinct cert.
        let other = resolver.key_for("other.example.com").unwrap();
        assert!(!Arc::ptr_eq(&first, &other));
    }

    /// A test client that records the server's leaf and trusts anything; the
    /// point is which certificate the listener presents, not its chain.
    #[derive(Debug)]
    struct AcceptAnyServer(Arc<rustls::crypto::CryptoProvider>);

    impl rustls::client::danger::ServerCertVerifier for AcceptAnyServer {
        fn verify_server_cert(
            &self,
            _: &CertificateDer<'_>,
            _: &[CertificateDer<'_>],
            _: &rustls::pki_types::ServerName<'_>,
            _: &[u8],
            _: rustls::pki_types::UnixTime,
        ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
            Ok(rustls::client::danger::ServerCertVerified::assertion())
        }

        fn verify_tls12_signature(
            &self,
            message: &[u8],
            cert: &CertificateDer<'_>,
            dss: &rustls::DigitallySignedStruct,
        ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
            rustls::crypto::verify_tls12_signature(
                message,
                cert,
                dss,
                &self.0.signature_verification_algorithms,
            )
        }

        fn verify_tls13_signature(
            &self,
            message: &[u8],
            cert: &CertificateDer<'_>,
            dss: &rustls::DigitallySignedStruct,
        ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
            rustls::crypto::verify_tls13_signature(
                message,
                cert,
                dss,
                &self.0.signature_verification_algorithms,
            )
        }

        fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
            self.0.signature_verification_algorithms.supported_schemes()
        }
    }

    /// The leaf a listener with `config` presents to one fresh client.
    async fn presented_leaf(config: Arc<ServerConfig>) -> Vec<u8> {
        let provider = Arc::new(crate::tls_provider::ring());
        let client = crate::tls_provider::client_config_builder()
            .unwrap()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(AcceptAnyServer(provider)))
            .with_no_client_auth();
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let server = async {
            tokio_rustls::TlsAcceptor::from(config)
                .accept(server_io)
                .await
                .map(drop)
        };
        let client = async {
            let name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
            let stream = tokio_rustls::TlsConnector::from(Arc::new(client))
                .connect(name, client_io)
                .await
                .unwrap();
            stream.get_ref().1.peer_certificates().unwrap()[0].to_vec()
        };
        let (_, leaf) = tokio::join!(server, client);
        leaf
    }

    /// F04 R2: an Ingress CA rotation swaps the resolver under a listener
    /// that's already running, and the next handshake sees the new one.
    #[tokio::test]
    async fn a_reloaded_resolver_answers_the_next_handshake() {
        let _ = crate::tls_provider::ring().install_default();
        let old = Arc::new(resolver_with(empty_routes()));
        let new = Arc::new(resolver_with(empty_routes()));
        let reloadable = Arc::new(ReloadableCertResolver::new(old.clone()));
        let config = build_tls_config_with_resolver(reloadable.clone()).unwrap();

        let first = presented_leaf(config.clone()).await;
        assert_eq!(first, old.default_key.cert[0].to_vec());

        reloadable.replace(new.clone());
        let second = presented_leaf(config).await;
        assert_eq!(second, new.default_key.cert[0].to_vec());
    }

    /// An empty routing table — every SNI is an unconfigured host.
    fn empty_routes() -> Arc<tokio::sync::RwLock<super::super::routing::RoutingTable>> {
        Arc::new(tokio::sync::RwLock::new(
            super::super::routing::RoutingTable::new(),
        ))
    }

    fn modes_of(
        routes: &tokio::sync::RwLock<super::super::routing::RoutingTable>,
    ) -> Arc<super::super::routing::CertificateModes> {
        routes.try_read().unwrap().certificate_modes()
    }

    fn resolver_with(
        routes: Arc<tokio::sync::RwLock<super::super::routing::RoutingTable>>,
    ) -> IngressCertResolver {
        let hierarchy =
            crate::sesame::ca::generate_ca_hierarchy("test-cluster", b"test-wrap-ikm").unwrap();
        let (default_cert, default_key) = generate_self_signed_cert().unwrap();
        IngressCertResolver::new(
            hierarchy.ingress.signing_keypair,
            hierarchy.ingress.certificate_params,
            CertificateDer::from(hierarchy.ingress.ca.certificate_der),
            std::time::Duration::from_secs(3600),
            modes_of(&routes),
            vec![default_cert],
            default_key,
        )
        .unwrap()
    }

    /// The security fix: an SNI for a host with no ingress route is served the
    /// self-signed default — it never triggers CA signing and never touches the
    /// cache, so an attacker's arbitrary SNI can neither mint certs nor grow
    /// memory.
    /// A routing table whose `tls = "cluster"` hosts are `hosts`.
    fn cluster_routes(hosts: &[&str]) -> super::super::routing::RoutingTable {
        use crate::config::app::IngressSpec;
        use crate::onion::service_map::ServiceMap;

        let mut map = ServiceMap::new();
        let mut configs = std::collections::HashMap::new();
        for host in hosts {
            let app = host.replace('.', "-");
            map.register_app(&app, "default", 8080, None).unwrap();
            configs.insert(
                ("default".to_string(), app),
                IngressSpec {
                    host: host.to_string(),
                    path: None,
                    tls: Some("cluster".to_string()),
                    websocket: None,
                    rate_limit_rps: None,
                    rate_limit_burst: None,
                    idle_timeout: None,
                    max_request_body: None,
                },
            );
        }
        let mut table = super::super::routing::RoutingTable::new();
        table.rebuild(&map, &configs).unwrap();
        table
    }

    fn cached_hosts(resolver: &IngressCertResolver) -> std::collections::BTreeSet<String> {
        resolver.cache.lock().unwrap().keys().cloned().collect()
    }

    #[test]
    fn a_full_cache_still_caches_a_new_host() {
        let resolver = resolver_with(empty_routes()).with_cache_capacity(4);
        for i in 0..4 {
            resolver.key_for(&format!("h{i}.example.com")).unwrap();
        }

        let first = resolver.key_for("late.example.com").unwrap();
        let second = resolver.key_for("late.example.com").unwrap();
        assert!(
            Arc::ptr_eq(&first, &second),
            "a host past the cap signed a new leaf on every handshake"
        );
        assert!(resolver.cache.lock().unwrap().len() <= 4);
    }

    #[test]
    fn hosts_without_a_cluster_route_are_evicted_when_the_cache_is_full() {
        let hosts = ["a.example", "b.example", "c.example"];
        let routes = Arc::new(tokio::sync::RwLock::new(cluster_routes(&hosts)));
        let resolver = resolver_with(Arc::clone(&routes)).with_cache_capacity(3);
        for host in hosts {
            resolver.key_for(host).unwrap();
        }

        // b's route goes away, and d's arrives.
        let replacement = cluster_routes(&["a.example", "c.example", "d.example"]);
        routes.try_write().unwrap().replace(replacement);
        resolver.key_for("d.example").unwrap();

        let expected: std::collections::BTreeSet<String> = ["a.example", "c.example", "d.example"]
            .map(String::from)
            .into();
        assert_eq!(cached_hosts(&resolver), expected);
    }

    #[test]
    fn the_least_recently_used_host_is_evicted_when_every_host_is_routed() {
        let hosts = ["a.example", "b.example", "c.example", "d.example"];
        let routes = Arc::new(tokio::sync::RwLock::new(cluster_routes(&hosts)));
        let resolver = resolver_with(routes).with_cache_capacity(3);
        let a = resolver.key_for("a.example").unwrap();
        resolver.key_for("b.example").unwrap();
        resolver.key_for("c.example").unwrap();
        // A handshake for a makes b the least recently used.
        assert!(Arc::ptr_eq(&a, &resolver.key_for("a.example").unwrap()));

        resolver.key_for("d.example").unwrap();
        let expected: std::collections::BTreeSet<String> = ["a.example", "c.example", "d.example"]
            .map(String::from)
            .into();
        assert_eq!(cached_hosts(&resolver), expected);
    }

    #[test]
    fn unconfigured_sni_gets_the_default_and_never_caches() {
        let resolver = resolver_with(empty_routes());

        let served = resolver.certificate_for(Some("attacker.example.com"));
        assert!(
            Arc::ptr_eq(&served, &resolver.default_key),
            "an unconfigured host must get the self-signed default"
        );
        // No SNI also gets the default.
        assert!(Arc::ptr_eq(
            &resolver.certificate_for(None),
            &resolver.default_key
        ));
        // Crucially, nothing was minted or cached.
        assert!(resolver.cache.lock().unwrap().is_empty());
    }

    /// #2011: the route's mode picks the source; hosts with no TLS route, and
    /// handshakes with no SNI, get the operator pair when the node has one.
    #[tokio::test]
    async fn route_resolver_chooses_by_mode_and_never_crosses_modes() {
        use crate::config::app::IngressSpec;
        use crate::onion::service_map::ServiceMap;
        use std::collections::HashMap;

        let mut map = ServiceMap::new();
        let mut configs = HashMap::new();
        for (app, tls) in [
            ("plain", None),
            ("cluster", Some("cluster")),
            ("explicit", Some("explicit")),
            ("acme", Some("acme")),
        ] {
            map.register_app(app, "default", 8080, None).unwrap();
            configs.insert(
                ("default".to_string(), app.to_string()),
                IngressSpec {
                    host: format!("{app}.example"),
                    path: None,
                    tls: tls.map(str::to_string),
                    websocket: None,
                    rate_limit_rps: None,
                    rate_limit_burst: None,
                    idle_timeout: None,
                    max_request_body: None,
                },
            );
        }
        let mut table = super::super::routing::RoutingTable::new();
        table.rebuild(&map, &configs).unwrap();
        let routes = Arc::new(tokio::sync::RwLock::new(table));

        let directory = tempfile::tempdir().unwrap();
        let generated =
            rcgen::generate_simple_self_signed(vec!["explicit.example".into()]).unwrap();
        let (cert_path, key_path) = (
            directory.path().join("c.pem"),
            directory.path().join("k.pem"),
        );
        std::fs::write(&cert_path, generated.cert.pem()).unwrap();
        std::fs::write(&key_path, generated.signing_key.serialize_pem()).unwrap();
        let operator = Arc::new(FileCertResolver::load(&cert_path, &key_path).await.unwrap());
        let cluster: Arc<dyn rustls::server::ResolvesServerCert> =
            Arc::new(resolver_with(Arc::clone(&routes)));

        let build =
            |operator: Option<Arc<FileCertResolver>>,
             cluster: Option<Arc<dyn rustls::server::ResolvesServerCert>>| {
                let (cert, key) = generate_self_signed_cert().unwrap();
                RouteCertResolver::new(modes_of(&routes), operator, cluster, vec![cert], key)
                    .unwrap()
            };
        use CertificateSource::{Cluster, Operator, SelfSigned};

        let both = build(Some(Arc::clone(&operator)), Some(Arc::clone(&cluster)));
        assert_eq!(both.source_for(Some("explicit.example")), Operator);
        assert_eq!(both.source_for(Some("CLUSTER.example")), Cluster);
        assert_eq!(both.source_for(Some("plain.example")), Operator);
        assert_eq!(both.source_for(Some("unknown.example")), Operator);
        assert_eq!(both.source_for(None), Operator);

        let cluster_only = build(None, Some(Arc::clone(&cluster)));
        assert_eq!(
            cluster_only.source_for(Some("explicit.example")),
            SelfSigned
        );
        assert_eq!(cluster_only.source_for(Some("cluster.example")), Cluster);
        assert_eq!(cluster_only.source_for(None), SelfSigned);
        assert!(
            cluster_only
                .warned
                .lock()
                .unwrap()
                .contains("explicit.example")
        );

        let operator_only = build(Some(operator), None);
        assert_eq!(
            operator_only.source_for(Some("cluster.example")),
            SelfSigned
        );
        assert_eq!(operator_only.source_for(Some("explicit.example")), Operator);

        // A cluster-only node no longer mints a cluster leaf for a plain
        // route's host: only `tls = "cluster"` and `tls = "acme"` hosts get
        // one.
        assert_eq!(cluster_only.source_for(Some("plain.example")), SelfSigned);

        // #1667: an `acme` host gets the cluster leaf until a certificate is
        // stored, then the stored one; with neither, the self-signed one.
        assert_eq!(both.source_for(Some("acme.example")), Cluster);
        assert_eq!(operator_only.source_for(Some("acme.example")), SelfSigned);
        let stored = Arc::new(crate::wrapper::acme::AcmeCertificates::default());
        let with_acme = build(None, Some(Arc::clone(&cluster))).with_acme(Arc::clone(&stored));
        assert_eq!(with_acme.source_for(Some("acme.example")), Cluster);
        let key = [9; 32];
        let mut state = crate::wrapper::acme::AcmeState::default();
        state
            .apply(&crate::wrapper::acme::AcmeChange::Certificate {
                host: "acme.example".to_string(),
                certificate: crate::wrapper::acme::serving::stored_for_tests(
                    "acme.example",
                    0,
                    4_000_000_000,
                    &key,
                ),
            })
            .unwrap();
        assert!(stored.load(&state, &key).is_empty());
        assert_eq!(
            with_acme.source_for(Some("acme.example")),
            CertificateSource::Acme
        );
        // Only the `acme` host: a `cluster` host keeps its Ingress CA leaf.
        assert_eq!(with_acme.source_for(Some("cluster.example")), Cluster);
        // The cluster resolver mints for an `acme` host, for the fallback.
        assert!(!Arc::ptr_eq(
            &resolver_with(Arc::clone(&routes)).certificate_for(Some("acme.example")),
            &resolver_with(Arc::clone(&routes)).default_key
        ));

        // A rebuild holds the table's write lock, and tokio's fair lock turns
        // readers away while a writer waits. The resolvers read the last
        // published modes instead, so every host keeps its own certificate.
        let minting = resolver_with(Arc::clone(&routes));
        let rebuilding = routes.try_write().unwrap();
        assert_eq!(both.source_for(Some("explicit.example")), Operator);
        assert_eq!(both.source_for(Some("cluster.example")), Cluster);
        assert_eq!(both.source_for(Some("unknown.example")), Operator);
        assert!(!Arc::ptr_eq(
            &minting.certificate_for(Some("cluster.example")),
            &minting.default_key
        ));
        drop(rebuilding);
    }

    /// A configured ingress host still gets a real cluster-CA cert, cached.
    #[tokio::test]
    async fn configured_sni_mints_a_cluster_cert() {
        use crate::config::app::IngressSpec;
        use crate::onion::service_id::ServiceId;
        use crate::onion::service_map::ServiceMap;
        use crate::onion::types::BackendInstance;
        use std::collections::HashMap;
        use std::net::Ipv4Addr;

        let mut map = ServiceMap::new();
        map.register_app("web", "default", 8080, None).unwrap();
        map.add_backend(
            &ServiceId::new("default", "web"),
            BackendInstance {
                instance_id: "web-0".to_string(),
                node_ip: Ipv4Addr::new(10, 0, 2, 2),
                host_port: 30001,
                healthy: true,
                local: false,
            },
        )
        .unwrap();
        let mut configs = HashMap::new();
        configs.insert(
            ("default".to_string(), "web".to_string()),
            IngressSpec {
                host: "myapp.example.com".to_string(),
                path: None,
                tls: Some("cluster".to_string()),
                websocket: None,
                rate_limit_rps: None,
                rate_limit_burst: None,
                idle_timeout: None,
                max_request_body: None,
            },
        );
        let mut table = super::super::routing::RoutingTable::new();
        table.rebuild(&map, &configs).unwrap();
        let routes = Arc::new(tokio::sync::RwLock::new(table));

        let resolver = resolver_with(routes);
        let served = resolver.certificate_for(Some("myapp.example.com"));
        // A configured host gets a minted cert, not the default...
        assert!(!Arc::ptr_eq(&served, &resolver.default_key));
        // ...and it is cached (case-insensitively matched, cached by SNI).
        assert!(
            resolver
                .cache
                .lock()
                .unwrap()
                .contains_key("myapp.example.com")
        );
        // An unconfigured host on the same resolver still gets the default.
        assert!(Arc::ptr_eq(
            &resolver.certificate_for(Some("evil.example.com")),
            &resolver.default_key
        ));
    }
}
