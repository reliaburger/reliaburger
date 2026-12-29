//! Certificate Authority generation and signing.
//!
//! Generates the root CA and intermediate CAs (Node, Workload, Ingress)
//! using ECDSA P-256. Signs CSRs and issues certificates.

use std::time::Duration;

use rcgen::{
    BasicConstraints, CertificateParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose, IsCa,
    Issuer, KeyPair, KeyUsagePurpose, SanType, SerialNumber as RcgenSerial,
};
use ring::rand::{SecureRandom, SystemRandom};

use super::crypto;
use super::types::{CaRole, CaState, CertificateAuthority, SerialNumber};

/// Errors from CA operations.
#[derive(Debug, thiserror::Error)]
pub enum CaError {
    #[error("invalid certificate input: {0}")]
    InvalidInput(String),
    #[error("failed to generate keypair: {0}")]
    KeyGenFailed(String),
    #[error("failed to generate certificate: {0}")]
    CertGenFailed(String),
    #[error("failed to sign CSR: {0}")]
    SignFailed(String),
    #[error("crypto error: {0}")]
    Crypto(crypto::CryptoError),
}

crate::error_chain::cause_from!(CaError::Crypto(crypto::CryptoError),);

/// Duration constants for certificate lifetimes.
const ROOT_CA_LIFETIME: Duration = Duration::from_secs(10 * 365 * 24 * 3600); // 10 years
const INTERMEDIATE_CA_LIFETIME: Duration = Duration::from_secs(5 * 365 * 24 * 3600); // 5 years

/// How far every issued certificate's `not_before` is backdated, so a signer
/// and verifier whose clocks disagree by a few minutes still accept a
/// freshly issued certificate.
pub const CLOCK_SKEW_BACKDATE: Duration = Duration::from_secs(300);

/// Default lifetime of a node leaf certificate. Renewal replaces it at its
/// midpoint, so a healthy node rotates roughly every six months.
pub const NODE_LEAF_LIFETIME: Duration = Duration::from_secs(365 * 24 * 3600);

/// Default lifetime of a cluster-issued ingress leaf (`tls = "cluster"`).
pub const INGRESS_LEAF_LIFETIME: Duration = Duration::from_secs(90 * 24 * 3600);

/// Shortest leaf lifetime `[security] leaf_lifetime_override_secs` accepts.
/// Anything shorter would leave a node only a few minutes of slack to renew
/// through a leader election or a brief partition.
pub const MIN_LEAF_LIFETIME_OVERRIDE: Duration = Duration::from_secs(600);

/// The result of generating a CA: the CA struct for storage, plus
/// the raw private key DER (for the caller to use before wrapping).
pub struct GeneratedCa {
    /// The CA data for Raft storage (private key is wrapped).
    pub ca: CertificateAuthority,
    /// The raw private key DER (caller should zeroize after use).
    pub private_key_der: Vec<u8>,
    /// The rcgen keypair + certificate for signing child certs.
    pub signing_keypair: KeyPair,
    /// The rcgen certificate params (needed for signing child certs).
    pub certificate_params: CertificateParams,
}

/// Generate a self-signed root CA.
///
/// The root CA uses ECDSA P-256 and has a 10-year lifetime. The private
/// key is returned unwrapped — the caller is responsible for wrapping
/// it with `crypto::wrap_key` before storing.
pub fn generate_root_ca(cluster_name: &str, serial: SerialNumber) -> Result<GeneratedCa, CaError> {
    let key_pair = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)
        .map_err(|e| CaError::KeyGenFailed(e.to_string()))?;
    let private_key_der = key_pair.serialize_der();

    let mut params = CertificateParams::default();
    let mut dn = DistinguishedName::new();
    dn.push(
        DnType::CommonName,
        format!("Reliaburger Root CA - {cluster_name}"),
    );
    dn.push(DnType::OrganizationName, "Reliaburger");
    params.distinguished_name = dn;
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    params.serial_number = Some(RcgenSerial::from_slice(&serial.0.to_be_bytes()));
    set_validity(&mut params, ROOT_CA_LIFETIME)?;

    let certificate = params
        .clone()
        .self_signed(&key_pair)
        .map_err(|e| CaError::CertGenFailed(e.to_string()))?;
    let certificate_der = certificate.der().to_vec();

    let ca = CertificateAuthority {
        role: CaRole::Root,
        certificate_der,
        private_key_wrapped: None,
        serial,
        not_before: params.not_before.into(),
        not_after: params.not_after.into(),
        issuer_serial: None,
        generation: 0,
        state: CaState::Active,
    };

    Ok(GeneratedCa {
        ca,
        private_key_der,
        signing_keypair: key_pair,
        certificate_params: params,
    })
}

/// Generate an intermediate CA signed by a parent CA.
///
/// Used for Node CA, Workload CA, and Ingress CA. Each gets a 5-year
/// lifetime and is constrained to its specific purpose via key usage.
pub fn generate_intermediate_ca(
    role: CaRole,
    cluster_name: &str,
    serial: SerialNumber,
    parent_serial: SerialNumber,
    parent_keypair: &KeyPair,
    parent_params: &CertificateParams,
    wrapping_ikm: &[u8],
) -> Result<GeneratedCa, CaError> {
    let key_pair = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)
        .map_err(|e| CaError::KeyGenFailed(e.to_string()))?;
    let private_key_der = key_pair.serialize_der();
    let params = intermediate_ca_params(role, cluster_name, serial)?;

    let certificate = sign_as_issuer(params.clone(), &key_pair, parent_params, parent_keypair)
        .map_err(|e| CaError::CertGenFailed(e.to_string()))?;
    let certificate_der = certificate.der().to_vec();

    let wrapped = crypto::wrap_key(
        wrapping_ikm,
        &private_key_der,
        &intermediate_wrap_info(role)?,
    )?;

    let ca = CertificateAuthority {
        role,
        certificate_der,
        private_key_wrapped: Some(wrapped),
        serial,
        not_before: params.not_before.into(),
        not_after: params.not_after.into(),
        issuer_serial: Some(parent_serial),
        generation: 0,
        state: CaState::Active,
    };

    Ok(GeneratedCa {
        ca,
        private_key_der,
        signing_keypair: key_pair,
        certificate_params: params,
    })
}

/// The name an intermediate's certificate and key wrapping use for its role.
fn intermediate_role_name(role: CaRole) -> Result<&'static str, CaError> {
    match role {
        CaRole::Node => Ok("Node"),
        CaRole::Workload => Ok("Workload"),
        CaRole::Ingress => Ok("Ingress"),
        CaRole::Root => Err(CaError::InvalidInput(
            "root CA is not an intermediate".into(),
        )),
    }
}

/// The HKDF info an intermediate's wrapped private key is bound to.
pub(crate) fn intermediate_wrap_info(role: CaRole) -> Result<String, CaError> {
    Ok(format!(
        "reliaburger-{}-ca-wrap-v1",
        intermediate_role_name(role)?.to_lowercase()
    ))
}

/// The certificate params every intermediate of `role` gets: its name, a
/// path length of 0 (it signs leaves, never another CA), its key usages and
/// five years from now. `relish init` and `relish ca rotate` both use them.
fn intermediate_ca_params(
    role: CaRole,
    cluster_name: &str,
    serial: SerialNumber,
) -> Result<CertificateParams, CaError> {
    let role_name = intermediate_role_name(role)?;
    let mut params = CertificateParams::default();
    let mut dn = DistinguishedName::new();
    dn.push(
        DnType::CommonName,
        format!("Reliaburger {role_name} CA - {cluster_name}"),
    );
    dn.push(DnType::OrganizationName, "Reliaburger");
    params.distinguished_name = dn;
    // Path length 0 = can sign end-entity certs but not further sub-CAs
    params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
    params.key_usages = vec![
        KeyUsagePurpose::KeyCertSign,
        KeyUsagePurpose::CrlSign,
        KeyUsagePurpose::DigitalSignature,
    ];
    params.serial_number = Some(RcgenSerial::from_slice(&serial.0.to_be_bytes()));
    set_validity(&mut params, INTERMEDIATE_CA_LIFETIME)?;
    Ok(params)
}

/// Make the key for a new intermediate of `role` and a CSR for it: the
/// council's half of `relish ca rotate` (F04 R4).
///
/// Returns the CSR (DER) and the private key wrapped with `wrapping_ikm`,
/// the way `relish init` wraps an intermediate's key. The plaintext key
/// never leaves this function.
pub fn create_intermediate_csr(
    role: CaRole,
    wrapping_ikm: &[u8],
) -> Result<(Vec<u8>, super::types::WrappedKey), CaError> {
    let role_name = intermediate_role_name(role)?;
    let key_pair = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)
        .map_err(|e| CaError::KeyGenFailed(e.to_string()))?;
    let mut params = CertificateParams::default();
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, format!("Reliaburger {role_name} CA"));
    dn.push(DnType::OrganizationName, "Reliaburger");
    params.distinguished_name = dn;
    let csr = params
        .serialize_request(&key_pair)
        .map_err(|e| CaError::CertGenFailed(e.to_string()))?;
    let wrapped = crypto::wrap_key(
        wrapping_ikm,
        &key_pair.serialize_der(),
        &intermediate_wrap_info(role)?,
    )?;
    Ok((csr.der().to_vec(), wrapped))
}

/// Sign a cluster-made intermediate CSR with the root: the operator's half
/// of `relish ca rotate` (F04 R4).
///
/// Only the CSR's public key is used. The name, constraints and usages are
/// the ones every intermediate of `role` gets, so a CSR can't ask for more,
/// and the certificate never outlives the root. Returns the certificate DER.
pub fn sign_intermediate_csr(
    csr_der: &[u8],
    role: CaRole,
    cluster_name: &str,
    serial: SerialNumber,
    root_key_der: &[u8],
    root_certificate_der: &[u8],
) -> Result<Vec<u8>, CaError> {
    let csr_der = rustls::pki_types::CertificateSigningRequestDer::from(csr_der.to_vec());
    let csr = rcgen::CertificateSigningRequestParams::from_der(&csr_der)
        .map_err(|e| CaError::SignFailed(format!("failed to parse the intermediate CSR: {e}")))?;
    let root_key = rustls::pki_types::PrivateKeyDer::try_from(root_key_der.to_vec())
        .map_err(|e| CaError::SignFailed(format!("invalid root key DER: {e}")))?;
    let root_keypair = KeyPair::from_der_and_sign_algo(&root_key, &rcgen::PKCS_ECDSA_P256_SHA256)
        .map_err(|e| CaError::SignFailed(format!("invalid root key: {e}")))?;
    let root_params = issuer_params_from_der(root_certificate_der)?;

    let mut params = intermediate_ca_params(role, cluster_name, serial)?;
    bound_leaf_validity(&mut params, &root_params)?;
    let certificate = sign_as_issuer(params, &csr.public_key, &root_params, &root_keypair)
        .map_err(|e| CaError::SignFailed(e.to_string()))?;
    Ok(certificate.der().to_vec())
}

/// The SPIFFE-style URI that binds a certificate to a specific node id.
///
/// A node cert carries this as a URI SAN so a verifier can assert the peer
/// is the exact node it meant to reach, not merely *some* node the Node CA
/// signed (PKI3). The form mirrors the workload SPIFFE URIs.
pub fn node_spiffe_uri(node_id: &str) -> String {
    format!("spiffe://reliaburger/node/{node_id}")
}

/// Extract the node id from a `spiffe://reliaburger/node/<id>` URI, if it is
/// one. Returns `None` for any other URI shape.
pub fn node_id_from_spiffe_uri(uri: &str) -> Option<&str> {
    uri.strip_prefix("spiffe://reliaburger/node/")
}

/// Sign `params` around `subject_key` with the given CA: the one way the
/// cluster issues a non-root certificate.
///
/// The certificate carries an authority key identifier equal to the issuer's
/// subject key identifier. rcgen leaves that extension off by default, and
/// RFC 5280 requires it: strict verifiers, such as Python 3.13's default
/// `ssl` context, refuse a chain without it (#1497). The flag belongs here and
/// not in the shared params because rcgen refuses to put it in a CSR.
pub(crate) fn sign_as_issuer(
    mut params: CertificateParams,
    subject_key: &impl rcgen::PublicKeyData,
    issuer_params: &CertificateParams,
    issuer_keypair: &KeyPair,
) -> Result<rcgen::Certificate, rcgen::Error> {
    params.use_authority_key_identifier_extension = true;
    params.signed_by(
        subject_key,
        &Issuer::from_params(issuer_params, issuer_keypair),
    )
}

/// Reconstruct a CA's signing keypair and issuer params from stored state.
///
/// Unwraps the CA's private key with `wrapping_ikm` and rebuilds the rcgen
/// `KeyPair` + issuer `CertificateParams` from the stored certificate, so an
/// end-entity cert issued with them chains to the CA in the trust store. Used
/// by the ingress TLS resolver (M8), mirroring the join path's Node-CA rebuild.
///
/// Returns `None` when the role's CA is absent or its key isn't stored on this
/// node (e.g. the Root CA, whose key is sealed offline).
pub fn ca_signing_material(
    ca: &CertificateAuthority,
    wrapping_ikm: &[u8],
) -> Result<(KeyPair, CertificateParams), CaError> {
    let wrapped = ca
        .private_key_wrapped
        .as_ref()
        .ok_or_else(|| CaError::KeyGenFailed("CA private key not stored on this node".into()))?;
    let key_der = crypto::unwrap_key(wrapping_ikm, wrapped, &intermediate_wrap_info(ca.role)?)
        .map_err(|e| CaError::KeyGenFailed(format!("unwrap CA key: {e}")))?;
    let key_der = rustls::pki_types::PrivateKeyDer::try_from(key_der)
        .map_err(|e| CaError::KeyGenFailed(format!("invalid CA key DER: {e}")))?;
    let keypair = KeyPair::from_der_and_sign_algo(&key_der, &rcgen::PKCS_ECDSA_P256_SHA256)
        .map_err(|e| CaError::KeyGenFailed(format!("invalid CA key: {e}")))?;
    let params = issuer_params_from_der(&ca.certificate_der)?;
    Ok((keypair, params))
}

/// Rebuild the issuer params a stored CA certificate signs with.
///
/// A leaf names its issuer by copying the CA's subject name, and the leaf's
/// validity is clamped to the CA's. So the params carry what an issuer needs,
/// read off the signed certificate: the subject name with its original
/// string types (a verifier compares names byte for byte), the validity
/// window, and the subject key identifier, which [`sign_as_issuer`] copies
/// byte for byte into the authority key identifier of everything these params
/// sign. They describe an issuer, not a certificate to re-create.
///
/// rcgen 0.13 had `CertificateParams::from_ca_cert_der` for this; 0.14 folds
/// it into `Issuer::from_ca_cert_der`, which hides the name and validity we
/// need to bound a leaf, so we read them here.
pub fn issuer_params_from_der(certificate_der: &[u8]) -> Result<CertificateParams, CaError> {
    use x509_parser::extensions::ParsedExtension;

    let invalid =
        |reason: String| CaError::InvalidInput(format!("invalid CA certificate: {reason}"));
    let (_, certificate) =
        x509_parser::parse_x509_certificate(certificate_der).map_err(|e| invalid(e.to_string()))?;

    let mut params = CertificateParams::default();
    params.distinguished_name = distinguished_name_from_x509(certificate.subject())?;
    for extension in certificate.extensions() {
        if let ParsedExtension::SubjectKeyIdentifier(key_id) = extension.parsed_extension() {
            params.key_identifier_method = rcgen::KeyIdMethod::PreSpecified(key_id.0.to_vec());
        }
    }
    let validity = certificate.validity();
    params.not_before = time::OffsetDateTime::from_unix_timestamp(validity.not_before.timestamp())
        .map_err(|e| invalid(format!("not_before: {e}")))?;
    params.not_after = time::OffsetDateTime::from_unix_timestamp(validity.not_after.timestamp())
        .map_err(|e| invalid(format!("not_after: {e}")))?;
    Ok(params)
}

/// Convert a parsed X.509 name into rcgen's form, keeping each attribute's
/// string type so rcgen re-encodes the same bytes.
fn distinguished_name_from_x509(
    name: &x509_parser::x509::X509Name<'_>,
) -> Result<DistinguishedName, CaError> {
    use x509_parser::der_parser::asn1_rs::Tag;

    let invalid = |reason: &str| CaError::InvalidInput(format!("invalid CA subject: {reason}"));
    let mut distinguished_name = DistinguishedName::new();
    for relative_name in name.iter() {
        let mut attributes = relative_name.iter();
        let (Some(attribute), None) = (attributes.next(), attributes.next()) else {
            return Err(invalid(
                "each name component must hold exactly one attribute",
            ));
        };
        let oid: Vec<u64> = attribute
            .attr_type()
            .iter()
            .ok_or_else(|| invalid("attribute type is not a valid OID"))?
            .collect();
        let value = attribute.attr_value();
        let text =
            std::str::from_utf8(value.data).map_err(|_| invalid("attribute is not valid text"))?;
        let value = match value.header.tag() {
            Tag::Utf8String => rcgen::DnValue::Utf8String(text.to_owned()),
            Tag::PrintableString => rcgen::DnValue::PrintableString(
                text.try_into()
                    .map_err(|_| invalid("not a printable string"))?,
            ),
            Tag::Ia5String => rcgen::DnValue::Ia5String(
                text.try_into().map_err(|_| invalid("not an IA5 string"))?,
            ),
            _ => return Err(invalid("unsupported attribute string type")),
        };
        distinguished_name.push(DnType::from_oid(&oid), value);
    }
    Ok(distinguished_name)
}

/// Issue a leaf with a centrally allocated 64-bit serial.
///
/// Returns the certificate DER, private key DER and unchanged serial.
pub fn issue_end_entity_cert(
    common_name: &str,
    serial: SerialNumber,
    lifetime: Duration,
    san_dns_names: &[String],
    extended_key_usage: &[ExtendedKeyUsagePurpose],
    ca_keypair: &KeyPair,
    ca_params: &CertificateParams,
) -> Result<(Vec<u8>, Vec<u8>, SerialNumber), CaError> {
    let (certificate, key) = sign_end_entity_cert(
        common_name,
        RcgenSerial::from_slice(&serial.0.to_be_bytes()),
        lifetime,
        san_dns_names,
        extended_key_usage,
        ca_keypair,
        ca_params,
    )?;
    Ok((certificate, key, serial))
}

/// Issue an ingress leaf with an independent positive 20-byte random serial.
///
/// Randomness failure refuses issuance. These serials are outside the node
/// revocation API's 64-bit identity space; no truncation or counter is used.
pub(crate) fn issue_ingress_leaf_cert(
    common_name: &str,
    lifetime: Duration,
    san_dns_names: &[String],
    ca_keypair: &KeyPair,
    ca_params: &CertificateParams,
) -> Result<(Vec<u8>, Vec<u8>), CaError> {
    let mut serial = [0u8; 20];
    SystemRandom::new().fill(&mut serial).map_err(|_| {
        CaError::CertGenFailed("operating system randomness unavailable for ingress serial".into())
    })?;
    // RFC 5280 limits serials to 20 octets. Keep a positive, non-zero value
    // with 158 random bits, disjoint from every centrally allocated u64.
    serial[0] = (serial[0] & 0x3f) | 0x40;
    sign_end_entity_cert(
        common_name,
        RcgenSerial::from_slice(&serial),
        lifetime,
        san_dns_names,
        &[ExtendedKeyUsagePurpose::ServerAuth],
        ca_keypair,
        ca_params,
    )
}

fn sign_end_entity_cert(
    common_name: &str,
    serial: RcgenSerial,
    lifetime: Duration,
    san_dns_names: &[String],
    extended_key_usage: &[ExtendedKeyUsagePurpose],
    ca_keypair: &KeyPair,
    ca_params: &CertificateParams,
) -> Result<(Vec<u8>, Vec<u8>), CaError> {
    let key_pair = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)
        .map_err(|e| CaError::KeyGenFailed(e.to_string()))?;
    let private_key_der = key_pair.serialize_der();

    let mut params = CertificateParams::default();
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, common_name);
    params.distinguished_name = dn;
    params.is_ca = IsCa::NoCa;
    params.key_usages = vec![
        KeyUsagePurpose::DigitalSignature,
        KeyUsagePurpose::KeyEncipherment,
    ];
    params.extended_key_usages = extended_key_usage.to_vec();
    params.serial_number = Some(serial);

    let mut all_sans: Vec<rcgen::SanType> = san_dns_names
        .iter()
        .map(|name| {
            name.clone()
                .try_into()
                .map(rcgen::SanType::DnsName)
                .map_err(|error| {
                    CaError::InvalidInput(format!("invalid DNS SAN {name:?}: {error}"))
                })
        })
        .collect::<Result<_, _>>()?;
    // Also add the CN as a SAN (modern TLS requires SAN)
    let common_san = common_name.to_string().try_into().map_err(|error| {
        CaError::InvalidInput(format!(
            "invalid common-name DNS SAN {common_name:?}: {error}"
        ))
    })?;
    all_sans.push(rcgen::SanType::DnsName(common_san));
    params.subject_alt_names = all_sans;

    set_validity(&mut params, lifetime)?;
    bound_leaf_validity(&mut params, ca_params)?;

    let certificate = sign_as_issuer(params, &key_pair, ca_params, ca_keypair)
        .map_err(|e| CaError::SignFailed(e.to_string()))?;
    let certificate_der = certificate.der().to_vec();

    Ok((certificate_der, private_key_der))
}

/// Issue a node certificate signed by the Node CA. Convenience wrapper
/// around `issue_end_entity_cert` with the right key usage for mTLS.
///
/// The certificate carries the node-id URI SAN
/// (`spiffe://reliaburger/node/<node_id>`) so a peer verifier can bind the
/// connection to the specific node (PKI3), plus the node id as a DNS SAN
/// for backwards compatibility with the CN-based checks.
pub fn issue_node_cert(
    node_id: &str,
    serial: SerialNumber,
    ca_keypair: &KeyPair,
    ca_params: &CertificateParams,
) -> Result<(Vec<u8>, Vec<u8>, SerialNumber), CaError> {
    let key_pair = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)
        .map_err(|e| CaError::KeyGenFailed(e.to_string()))?;
    let private_key_der = key_pair.serialize_der();
    let mut params = node_cert_params(node_id, serial, NODE_LEAF_LIFETIME)?;
    bound_leaf_validity(&mut params, ca_params)?;

    let certificate = sign_as_issuer(params, &key_pair, ca_params, ca_keypair)
        .map_err(|e| CaError::SignFailed(e.to_string()))?;

    Ok((certificate.der().to_vec(), private_key_der, serial))
}

/// Validate a node CSR and sign it with the Node CA (PKI4).
///
/// The joiner generates its own keypair and CSR; only the CSR travels to the
/// issuer, so the private key never leaves the joining node. As with workload
/// CSRs (PKI6), the only thing taken from the CSR is its public key — every
/// other field, the node-id URI SAN in particular, is rebuilt server-side from
/// `node_id`, so a CSR that smuggles extra SANs never gets them signed.
///
/// `lifetime` is the issuing member's node leaf lifetime: normally
/// [`NODE_LEAF_LIFETIME`], shorter when that member carries
/// `[security] leaf_lifetime_override_secs`. The issuer's CA validity still
/// clamps it.
///
/// `address` is where the issuer saw the node: the source of its join or
/// renewal request. A routable one becomes an IP SAN, so a strict client can
/// connect by address (#1508); it never comes from the CSR, which could claim
/// another node's.
///
/// Returns `(certificate_der, serial)`.
pub fn sign_node_csr(
    csr_der: &[u8],
    node_id: &str,
    serial: SerialNumber,
    lifetime: Duration,
    ca_keypair: &KeyPair,
    ca_params: &CertificateParams,
    address: Option<std::net::IpAddr>,
) -> Result<(Vec<u8>, SerialNumber), CaError> {
    let csr_der_owned: Vec<u8> = csr_der.to_vec();
    let csr_der_ref = rustls::pki_types::CertificateSigningRequestDer::from(csr_der_owned);
    let csr_params = rcgen::CertificateSigningRequestParams::from_der(&csr_der_ref)
        .map_err(|e| CaError::SignFailed(format!("failed to parse node CSR: {e}")))?;

    let mut params = node_cert_params(node_id, serial, lifetime)?;
    if let Some(address) = address.filter(|address| names_a_machine(*address)) {
        params.subject_alt_names.push(SanType::IpAddress(address));
    }
    bound_leaf_validity(&mut params, ca_params)?;
    let certificate = sign_as_issuer(params, &csr_params.public_key, ca_params, ca_keypair)
        .map_err(|e| CaError::SignFailed(e.to_string()))?;

    Ok((certificate.der().to_vec(), serial))
}

/// Whether `address` can name a node to a client elsewhere: not loopback,
/// which would name the client's own machine, and not unspecified.
pub fn names_a_machine(address: std::net::IpAddr) -> bool {
    !address.is_loopback() && !address.is_unspecified()
}

/// The IP SANs a DER certificate names, in order. An unparsable
/// certificate names none.
pub fn ip_sans(cert_der: &[u8]) -> Vec<std::net::IpAddr> {
    let Ok((_, cert)) = x509_parser::parse_x509_certificate(cert_der) else {
        return Vec::new();
    };
    let Ok(Some(extension)) = cert.subject_alternative_name() else {
        return Vec::new();
    };
    extension
        .value
        .general_names
        .iter()
        .filter_map(|name| match name {
            x509_parser::extensions::GeneralName::IPAddress(bytes) => {
                if let Ok(octets) = <[u8; 4]>::try_from(*bytes) {
                    Some(std::net::IpAddr::from(octets))
                } else {
                    <[u8; 16]>::try_from(*bytes)
                        .ok()
                        .map(std::net::IpAddr::from)
                }
            }
            _ => None,
        })
        .collect()
}

pub(crate) fn bound_leaf_validity(
    params: &mut CertificateParams,
    issuer: &CertificateParams,
) -> Result<(), CaError> {
    // `set_validity` backdated the start; judge the issuer at the real issuing
    // instant, or an issuer that expired minutes ago could still sign.
    let issued_at = params.not_before + CLOCK_SKEW_BACKDATE;
    if issued_at < issuer.not_before || issued_at >= issuer.not_after {
        return Err(CaError::InvalidInput(
            "issuer is outside its validity period".into(),
        ));
    }
    params.not_before = params.not_before.max(issuer.not_before);
    params.not_after = params.not_after.min(issuer.not_after);
    Ok(())
}

/// Build the certificate params for a node certificate (shared by the
/// self-issued and CSR-signed paths).
fn node_cert_params(
    node_id: &str,
    serial: SerialNumber,
    lifetime: Duration,
) -> Result<CertificateParams, CaError> {
    let mut params = CertificateParams::default();
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, node_id);
    params.distinguished_name = dn;
    params.is_ca = IsCa::NoCa;
    params.key_usages = vec![
        KeyUsagePurpose::DigitalSignature,
        KeyUsagePurpose::KeyEncipherment,
    ];
    params.extended_key_usages = vec![
        ExtendedKeyUsagePurpose::ServerAuth,
        ExtendedKeyUsagePurpose::ClientAuth,
    ];
    params.serial_number = Some(RcgenSerial::from_slice(&serial.0.to_be_bytes()));

    let uri = node_spiffe_uri(node_id);
    let uri_san = SanType::URI(
        uri.try_into()
            .map_err(|e: rcgen::Error| CaError::CertGenFailed(e.to_string()))?,
    );
    let mut sans = vec![uri_san];
    // The node id doubles as a DNS SAN for compatibility with CN-based checks.
    if let Ok(dns) = node_id.to_string().try_into() {
        sans.push(SanType::DnsName(dns));
    }
    params.subject_alt_names = sans;

    set_validity(&mut params, lifetime)?;
    Ok(params)
}

/// Generate a node keypair and CSR (PKI4, joiner side).
///
/// Returns `(csr_der, private_key_der)`. The private key stays on the joiner;
/// only the CSR is sent to the issuing cluster member.
pub fn create_node_csr(node_id: &str) -> Result<(Vec<u8>, Vec<u8>), CaError> {
    let key_pair = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)
        .map_err(|e| CaError::KeyGenFailed(e.to_string()))?;
    let private_key_der = key_pair.serialize_der();

    let mut params = CertificateParams::default();
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, node_id);
    params.distinguished_name = dn;
    params.is_ca = IsCa::NoCa;

    let uri = node_spiffe_uri(node_id);
    let uri_san = SanType::URI(
        uri.try_into()
            .map_err(|e: rcgen::Error| CaError::CertGenFailed(e.to_string()))?,
    );
    params.subject_alt_names = vec![uri_san];

    let csr = params
        .serialize_request(&key_pair)
        .map_err(|e| CaError::CertGenFailed(e.to_string()))?;
    Ok((csr.der().to_vec(), private_key_der))
}

// ---------------------------------------------------------------------------
// Full CA hierarchy generation
// ---------------------------------------------------------------------------

/// The complete CA hierarchy generated during `relish init`.
pub struct CaHierarchy {
    /// Root CA (private key will be sealed and deleted from memory).
    pub root: GeneratedCa,
    /// Node CA for inter-node mTLS certificates.
    pub node: GeneratedCa,
    /// Workload CA for SPIFFE workload identity certificates.
    pub workload: GeneratedCa,
    /// Ingress CA for ingress TLS certificates.
    pub ingress: GeneratedCa,
}

/// Generate the full CA hierarchy for a new cluster.
///
/// Creates Root CA → {Node CA, Workload CA, Ingress CA}. All intermediate
/// CA private keys are wrapped with `wrapping_ikm`.
pub fn generate_ca_hierarchy(
    cluster_name: &str,
    wrapping_ikm: &[u8],
) -> Result<CaHierarchy, CaError> {
    let mut next_serial = 1u64;

    // Root CA
    let root = generate_root_ca(cluster_name, SerialNumber(next_serial))?;
    let root_serial = SerialNumber(next_serial);
    next_serial += 1;

    // Node CA
    let node = generate_intermediate_ca(
        CaRole::Node,
        cluster_name,
        SerialNumber(next_serial),
        root_serial,
        &root.signing_keypair,
        &root.certificate_params,
        wrapping_ikm,
    )?;
    next_serial += 1;

    // Workload CA
    let workload = generate_intermediate_ca(
        CaRole::Workload,
        cluster_name,
        SerialNumber(next_serial),
        root_serial,
        &root.signing_keypair,
        &root.certificate_params,
        wrapping_ikm,
    )?;
    next_serial += 1;

    // Ingress CA
    let ingress = generate_intermediate_ca(
        CaRole::Ingress,
        cluster_name,
        SerialNumber(next_serial),
        root_serial,
        &root.signing_keypair,
        &root.certificate_params,
        wrapping_ikm,
    )?;
    let _ = next_serial; // suppress unused warning

    Ok(CaHierarchy {
        root,
        node,
        workload,
        ingress,
    })
}

// ---------------------------------------------------------------------------
// Join token generation
// ---------------------------------------------------------------------------

/// Generate a one-time join token.
///
/// Returns `(token_plaintext_hex, token_hash)`. The plaintext is shown
/// to the admin once; only the hash is stored in Raft.
pub fn generate_join_token() -> Result<(String, [u8; 32]), CaError> {
    let rng = SystemRandom::new();
    let mut token_bytes = [0u8; 32];
    rng.fill(&mut token_bytes)
        .map_err(|_| CaError::KeyGenFailed("RNG failed for join token".to_string()))?;

    let token_hex = format!("rbrg_join_1_{}", hex::encode(token_bytes));

    // Hash with SHA-256 for storage
    let hash = ring::digest::digest(&ring::digest::SHA256, &token_bytes);
    let mut token_hash = [0u8; 32];
    token_hash.copy_from_slice(hash.as_ref());

    Ok((token_hex, token_hash))
}

/// Verify a join token against its stored hash.
pub fn verify_join_token(token_plaintext: &str, stored_hash: &[u8; 32]) -> bool {
    let Some(hex_part) = token_plaintext.strip_prefix("rbrg_join_1_") else {
        return false;
    };
    let Ok(token_bytes) = hex::decode(hex_part) else {
        return false;
    };
    let hash = ring::digest::digest(&ring::digest::SHA256, &token_bytes);
    constant_time_eq(hash.as_ref(), stored_hash)
}

/// Constant-time byte-slice equality (PKI10).
///
/// A plain `==` on a hash short-circuits at the first differing byte, so the
/// time it takes to reject leaks how many leading bytes matched — enough to
/// mount a byte-at-a-time forgery. This reads both slices fully and folds every
/// byte difference into one accumulator, so the running time depends only on
/// the length, not the contents. `ring::constant_time` is deprecated and
/// pulling in `subtle` as a direct dependency isn't warranted for a 32-byte
/// compare, so we spell it out. Join-token and API-token digests both use it.
pub(crate) fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

// ---------------------------------------------------------------------------
// Precise validity shared by all CA and node issuance paths.
// ---------------------------------------------------------------------------

pub(crate) fn set_validity(
    params: &mut CertificateParams,
    lifetime: Duration,
) -> Result<(), CaError> {
    // X.509 encodes whole seconds. Use that same instant for storage metadata.
    let now = time::OffsetDateTime::now_utc();
    let now = time::OffsetDateTime::from_unix_timestamp(now.unix_timestamp())
        .map_err(|error| CaError::CertGenFailed(error.to_string()))?;
    // Backdate the start so a verifier whose clock runs a little behind the
    // issuer's still accepts the certificate. The lifetime counts from now,
    // so the backdate never shortens it.
    let not_before = now - CLOCK_SKEW_BACKDATE;
    let lifetime = time::Duration::try_from(lifetime)
        .map_err(|_| CaError::CertGenFailed("certificate lifetime is out of range".into()))?;
    let not_after = now
        .checked_add(lifetime)
        .filter(|end| end.unix_timestamp() > now.unix_timestamp())
        .ok_or_else(|| {
            CaError::CertGenFailed(
                "certificate lifetime must be at least one second and fit the supported date range"
                    .into(),
            )
        })?;
    params.not_before = not_before;
    params.not_after = not_after;
    Ok(())
}

#[cfg(test)]
pub(crate) mod key_identifier_checks {
    use x509_parser::extensions::ParsedExtension;

    /// A certificate's subject key identifier and the key identifier in
    /// its authority key identifier, when it carries them.
    pub(crate) fn key_identifiers(der: &[u8]) -> (Option<Vec<u8>>, Option<Vec<u8>>) {
        let (_, certificate) = x509_parser::parse_x509_certificate(der).unwrap();
        let mut subject = None;
        let mut authority = None;
        for extension in certificate.extensions() {
            match extension.parsed_extension() {
                ParsedExtension::SubjectKeyIdentifier(key_id) => subject = Some(key_id.0.to_vec()),
                ParsedExtension::AuthorityKeyIdentifier(aki) => {
                    authority = aki.key_identifier.as_ref().map(|key_id| key_id.0.to_vec());
                }
                _ => {}
            }
        }
        (subject, authority)
    }

    /// Assert `child` names `issuer` by key: its authority key identifier is
    /// the issuer's subject key identifier, byte for byte.
    pub(crate) fn assert_names_issuer_by_key(child: &[u8], issuer: &[u8]) {
        let (issuer_ski, _) = key_identifiers(issuer);
        let issuer_ski = issuer_ski.expect("the issuing CA carries a subject key identifier");
        let (_, child_aki) = key_identifiers(child);
        assert_eq!(
            child_aki.as_deref(),
            Some(issuer_ski.as_slice()),
            "the authority key identifier must equal the issuer's subject key identifier"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sesame::cert;
    use key_identifier_checks::{assert_names_issuer_by_key, key_identifiers};
    use std::time::SystemTime;

    #[test]
    fn invalid_certificate_names_return_errors() {
        let root = generate_root_ca("test", SerialNumber(1)).unwrap();
        assert!(
            issue_end_entity_cert(
                "api.test",
                SerialNumber(2),
                Duration::from_secs(90),
                &["☃.test".to_string()],
                &[],
                &root.signing_keypair,
                &root.certificate_params
            )
            .is_err()
        );
    }

    #[test]
    fn root_role_is_refused_as_an_intermediate() {
        let root = generate_root_ca("test", SerialNumber(1)).unwrap();
        assert!(
            generate_intermediate_ca(
                CaRole::Root,
                "test",
                SerialNumber(2),
                root.ca.serial,
                &root.signing_keypair,
                &root.certificate_params,
                b"test"
            )
            .is_err()
        );
    }

    #[test]
    fn short_lived_certificates_retain_their_full_validity_window() {
        let root = generate_root_ca("test", SerialNumber(1)).unwrap();
        let (der, _, _) = issue_end_entity_cert(
            "api.test",
            SerialNumber(2),
            Duration::from_secs(90),
            &[],
            &[ExtendedKeyUsagePurpose::ServerAuth],
            &root.signing_keypair,
            &root.certificate_params,
        )
        .unwrap();
        let (_, cert) = x509_parser::parse_x509_certificate(&der).unwrap();
        let now = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        assert!(cert.validity().not_before.timestamp() <= now - 299);
        assert!(cert.validity().not_after.timestamp() >= now + 89);
        assert_eq!(
            cert.validity().not_after.timestamp() - cert.validity().not_before.timestamp(),
            90 + CLOCK_SKEW_BACKDATE.as_secs() as i64
        );
        let (_, parsed_root) =
            x509_parser::parse_x509_certificate(&root.ca.certificate_der).unwrap();
        assert_eq!(
            parsed_root.validity().not_before.timestamp(),
            root.ca
                .not_before
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_secs() as i64
        );
        assert_eq!(
            parsed_root.validity().not_after.timestamp(),
            root.ca
                .not_after
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_secs() as i64
        );
    }

    #[test]
    fn generate_root_ca_produces_valid_cert() {
        let root = generate_root_ca("test-cluster", SerialNumber(1)).unwrap();
        assert_eq!(root.ca.role, CaRole::Root);
        assert!(!root.ca.certificate_der.is_empty());
        assert!(!root.private_key_der.is_empty());
        assert!(root.ca.private_key_wrapped.is_none());
        assert_eq!(root.ca.serial, SerialNumber(1));
        assert!(root.ca.not_after > root.ca.not_before);

        // Parse the DER certificate and verify it's self-signed
        let (_, cert) = x509_parser::parse_x509_certificate(&root.ca.certificate_der).unwrap();
        assert!(cert.subject().to_string().contains("Reliaburger Root CA"));
        assert!(cert.is_ca());
    }

    #[test]
    fn generate_intermediate_ca_signed_by_root() {
        let root = generate_root_ca("test-cluster", SerialNumber(1)).unwrap();
        let wrapping_ikm = b"test-wrapping-material";

        let node_ca = generate_intermediate_ca(
            CaRole::Node,
            "test-cluster",
            SerialNumber(2),
            SerialNumber(1),
            &root.signing_keypair,
            &root.certificate_params,
            wrapping_ikm,
        )
        .unwrap();

        assert_eq!(node_ca.ca.role, CaRole::Node);
        assert_eq!(node_ca.ca.serial, SerialNumber(2));
        assert_eq!(node_ca.ca.issuer_serial, Some(SerialNumber(1)));
        assert!(node_ca.ca.private_key_wrapped.is_some());

        // Verify the intermediate cert is a CA
        let (_, cert) = x509_parser::parse_x509_certificate(&node_ca.ca.certificate_der).unwrap();
        assert!(cert.is_ca());
        assert!(cert.subject().to_string().contains("Node CA"));
    }

    #[test]
    fn intermediate_ca_wrapped_key_can_be_unwrapped() {
        let root = generate_root_ca("test-cluster", SerialNumber(1)).unwrap();
        let wrapping_ikm = b"test-wrapping-material";

        let node_ca = generate_intermediate_ca(
            CaRole::Node,
            "test-cluster",
            SerialNumber(2),
            SerialNumber(1),
            &root.signing_keypair,
            &root.certificate_params,
            wrapping_ikm,
        )
        .unwrap();

        let wrapped = node_ca.ca.private_key_wrapped.as_ref().unwrap();
        let unwrapped = crypto::unwrap_key(
            wrapping_ikm,
            wrapped,
            &intermediate_wrap_info(CaRole::Node).unwrap(),
        )
        .unwrap();
        assert_eq!(unwrapped, node_ca.private_key_der);
    }

    #[test]
    fn a_root_signed_intermediate_csr_chains_to_the_root_and_keeps_the_cluster_key() {
        let root = generate_root_ca("rotate", SerialNumber(1)).unwrap();
        let ikm = b"rotate-ikm";
        let (csr, wrapped) = create_intermediate_csr(CaRole::Node, ikm).unwrap();

        let certificate = sign_intermediate_csr(
            &csr,
            CaRole::Node,
            "rotate",
            SerialNumber(42),
            &root.private_key_der,
            &root.ca.certificate_der,
        )
        .unwrap();

        cert::verify_signature(&certificate, &root.ca.certificate_der).unwrap();
        cert::check_issuer_binding(&certificate, &root.ca.certificate_der).unwrap();
        assert_eq!(
            cert::serial_from_der(&certificate).unwrap(),
            SerialNumber(42)
        );

        // The certificate carries the key the cluster wrapped, so the
        // cluster can sign leaves with it once the rotation begins.
        let ca = CertificateAuthority {
            role: CaRole::Node,
            certificate_der: certificate,
            private_key_wrapped: Some(wrapped),
            serial: SerialNumber(42),
            not_before: std::time::SystemTime::now(),
            not_after: std::time::SystemTime::now(),
            issuer_serial: Some(SerialNumber(1)),
            generation: 1,
            state: CaState::Active,
        };
        let (keypair, params) = ca_signing_material(&ca, ikm).unwrap();
        let (leaf, _, _) = issue_node_cert("node-a", SerialNumber(43), &keypair, &params).unwrap();
        cert::validate_chain(&leaf, &ca.certificate_der, &root.ca.certificate_der).unwrap();
    }

    #[test]
    fn an_intermediate_csr_for_the_root_role_is_refused() {
        assert!(matches!(
            create_intermediate_csr(CaRole::Root, b"ikm"),
            Err(CaError::InvalidInput(_))
        ));
        let root = generate_root_ca("rotate", SerialNumber(1)).unwrap();
        let (csr, _) = create_intermediate_csr(CaRole::Node, b"ikm").unwrap();
        assert!(matches!(
            sign_intermediate_csr(
                &csr,
                CaRole::Root,
                "rotate",
                SerialNumber(2),
                &root.private_key_der,
                &root.ca.certificate_der,
            ),
            Err(CaError::InvalidInput(_))
        ));
    }

    #[test]
    fn signing_with_a_key_that_is_not_the_roots_does_not_chain() {
        let root = generate_root_ca("rotate", SerialNumber(1)).unwrap();
        let impostor = generate_root_ca("rotate", SerialNumber(1)).unwrap();
        let (csr, _) = create_intermediate_csr(CaRole::Node, b"ikm").unwrap();
        let certificate = sign_intermediate_csr(
            &csr,
            CaRole::Node,
            "rotate",
            SerialNumber(2),
            &impostor.private_key_der,
            &root.ca.certificate_der,
        )
        .unwrap();
        assert!(cert::verify_signature(&certificate, &root.ca.certificate_der).is_err());
    }

    #[test]
    fn generate_full_ca_hierarchy() {
        let wrapping_ikm = b"master-secret-for-test";
        let hierarchy = generate_ca_hierarchy("prod", wrapping_ikm).unwrap();

        assert_eq!(hierarchy.root.ca.role, CaRole::Root);
        assert_eq!(hierarchy.node.ca.role, CaRole::Node);
        assert_eq!(hierarchy.workload.ca.role, CaRole::Workload);
        assert_eq!(hierarchy.ingress.ca.role, CaRole::Ingress);

        // All intermediates should chain to root
        assert_eq!(
            hierarchy.node.ca.issuer_serial,
            Some(hierarchy.root.ca.serial)
        );
        assert_eq!(
            hierarchy.workload.ca.issuer_serial,
            Some(hierarchy.root.ca.serial)
        );
        assert_eq!(
            hierarchy.ingress.ca.issuer_serial,
            Some(hierarchy.root.ca.serial)
        );
    }

    #[test]
    fn freshly_issued_certificates_tolerate_a_verifier_clock_one_minute_behind() {
        let hierarchy = generate_ca_hierarchy("test", b"test-ikm").unwrap();
        let (node_der, _, _) = issue_node_cert(
            "node-01",
            SerialNumber(10),
            &hierarchy.node.signing_keypair,
            &hierarchy.node.certificate_params,
        )
        .unwrap();
        let (csr_der, _) = create_node_csr("node-02").unwrap();
        let (csr_signed_der, _) = sign_node_csr(
            &csr_der,
            "node-02",
            SerialNumber(11),
            NODE_LEAF_LIFETIME,
            &hierarchy.node.signing_keypair,
            &hierarchy.node.certificate_params,
            None,
        )
        .unwrap();
        let (leaf_der, _, _) = issue_end_entity_cert(
            "api.test",
            SerialNumber(12),
            Duration::from_secs(90),
            &[],
            &[ExtendedKeyUsagePurpose::ServerAuth],
            &hierarchy.ingress.signing_keypair,
            &hierarchy.ingress.certificate_params,
        )
        .unwrap();

        let a_minute_ago = SystemTime::now() - Duration::from_secs(60);
        for (name, der) in [
            ("root", &hierarchy.root.ca.certificate_der),
            ("node CA", &hierarchy.node.ca.certificate_der),
            ("node", &node_der),
            ("CSR-signed node", &csr_signed_der),
            ("end-entity", &leaf_der),
        ] {
            assert!(
                crate::sesame::cert::check_validity_at(der, a_minute_ago).is_ok(),
                "{name} certificate must be valid for a verifier 60 s behind"
            );
        }
    }

    #[test]
    fn issue_node_cert_signed_by_node_ca() {
        let wrapping_ikm = b"test-ikm";
        let hierarchy = generate_ca_hierarchy("test", wrapping_ikm).unwrap();

        let (cert_der, key_der, serial) = issue_node_cert(
            "node-01",
            SerialNumber(10),
            &hierarchy.node.signing_keypair,
            &hierarchy.node.certificate_params,
        )
        .unwrap();

        assert!(!cert_der.is_empty());
        assert!(!key_der.is_empty());
        assert_eq!(serial, SerialNumber(10));

        // Parse and verify it's an end-entity cert
        let (_, cert) = x509_parser::parse_x509_certificate(&cert_der).unwrap();
        assert!(!cert.is_ca());
        assert!(cert.subject().to_string().contains("node-01"));
    }

    #[test]
    fn join_token_generation_and_verification() {
        let (token, hash) = generate_join_token().unwrap();
        assert!(token.starts_with("rbrg_join_1_"));
        assert!(verify_join_token(&token, &hash));
    }

    #[test]
    fn join_token_wrong_token_fails_verification() {
        let (_token, hash) = generate_join_token().unwrap();
        assert!(!verify_join_token("rbrg_join_1_deadbeef", &hash));
    }

    #[test]
    fn join_token_invalid_format_fails_verification() {
        let hash = [0u8; 32];
        assert!(!verify_join_token("not-a-token", &hash));
        assert!(!verify_join_token("rbrg_join_1_not-hex!", &hash));
    }

    #[test]
    fn constant_time_eq_matches_semantics_of_plain_eq() {
        assert!(constant_time_eq(b"", b""));
        assert!(constant_time_eq(&[1, 2, 3], &[1, 2, 3]));
        assert!(!constant_time_eq(&[1, 2, 3], &[1, 2, 4]));
        assert!(!constant_time_eq(&[1, 2, 3], &[1, 2]));
        assert!(!constant_time_eq(&[0xFF; 32], &[0x00; 32]));
    }

    #[test]
    fn wrong_token_fails_via_constant_time_path() {
        // PKI10: verify_join_token routes through the constant-time compare;
        // a valid token verifies, a wrong one of the same shape does not.
        let (token, hash) = generate_join_token().unwrap();
        assert!(verify_join_token(&token, &hash));
        let (other, _) = generate_join_token().unwrap();
        assert!(!verify_join_token(&other, &hash));
    }

    #[test]
    fn issued_node_cert_carries_the_node_id_uri_san() {
        let hierarchy = generate_ca_hierarchy("test", b"ikm").unwrap();
        let (cert_der, _key, _serial) = issue_node_cert(
            "node-07",
            SerialNumber(10),
            &hierarchy.node.signing_keypair,
            &hierarchy.node.certificate_params,
        )
        .unwrap();

        let (_, cert) = x509_parser::parse_x509_certificate(&cert_der).unwrap();
        let sans: Vec<String> = cert
            .subject_alternative_name()
            .ok()
            .flatten()
            .map(|ext| {
                ext.value
                    .general_names
                    .iter()
                    .filter_map(|gn| match gn {
                        x509_parser::extensions::GeneralName::URI(u) => Some(u.to_string()),
                        _ => None,
                    })
                    .collect()
            })
            .unwrap_or_default();
        assert!(
            sans.contains(&node_spiffe_uri("node-07")),
            "node cert should carry its node-id URI SAN, got: {sans:?}"
        );
    }

    #[test]
    fn sign_node_csr_binds_the_expected_node_id_not_the_csr_subject() {
        let hierarchy = generate_ca_hierarchy("test", b"ikm").unwrap();
        // The joiner asks for "node-evil" in its CSR, but the issuer signs for
        // the node id *it* validated ("node-good"): the CSR subject/SAN is
        // never trusted, only its public key.
        let (csr_der, private_key_der) = create_node_csr("node-evil").unwrap();

        let (cert_der, _serial) = sign_node_csr(
            &csr_der,
            "node-good",
            SerialNumber(11),
            NODE_LEAF_LIFETIME,
            &hierarchy.node.signing_keypair,
            &hierarchy.node.certificate_params,
            None,
        )
        .unwrap();

        // The private key never left the joiner: it is not derivable from the
        // returned cert, and the returned material is a cert only.
        assert!(!private_key_der.is_empty());

        let (_, cert) = x509_parser::parse_x509_certificate(&cert_der).unwrap();
        assert!(cert.subject().to_string().contains("node-good"));
        assert!(!cert.subject().to_string().contains("node-evil"));

        // Chains to the Node CA that signed it.
        crate::sesame::cert::verify_signature(&cert_der, &hierarchy.node.ca.certificate_der)
            .unwrap();
    }

    /// #1508: a strict client that connects by address checks an IP SAN.
    /// The issuer names the address it saw the node at, and leaves out one
    /// that names no machine on the network.
    #[test]
    fn a_node_certificate_names_the_address_the_issuer_saw() {
        let hierarchy = generate_ca_hierarchy("test", b"ikm").unwrap();
        let (csr_der, _) = create_node_csr("node-2").unwrap();
        let sign = |address: Option<&str>| {
            sign_node_csr(
                &csr_der,
                "node-2",
                SerialNumber(12),
                NODE_LEAF_LIFETIME,
                &hierarchy.node.signing_keypair,
                &hierarchy.node.certificate_params,
                address.map(|address| address.parse().unwrap()),
            )
            .unwrap()
            .0
        };
        assert_eq!(
            ip_sans(&sign(Some("10.0.0.5"))),
            ["10.0.0.5".parse::<std::net::IpAddr>().unwrap()]
        );
        assert_eq!(
            ip_sans(&sign(Some("fd00::5"))),
            ["fd00::5".parse::<std::net::IpAddr>().unwrap()]
        );
        for nowhere in [None, Some("127.0.0.1"), Some("::1"), Some("0.0.0.0")] {
            assert!(ip_sans(&sign(nowhere)).is_empty(), "{nowhere:?}");
        }
        // The node id stays bound whatever the address.
        let signed = sign(Some("10.0.0.5"));
        let (_, cert) = x509_parser::parse_x509_certificate(&signed).unwrap();
        assert!(cert.subject().to_string().contains("node-2"));
    }

    #[test]
    fn node_id_from_spiffe_uri_round_trips() {
        assert_eq!(
            node_id_from_spiffe_uri(&node_spiffe_uri("node-42")),
            Some("node-42")
        );
        assert_eq!(
            node_id_from_spiffe_uri("spiffe://reliaburger/app/foo"),
            None
        );
        assert_eq!(node_id_from_spiffe_uri("https://example"), None);
    }

    fn signed_window_secs(der: &[u8]) -> i64 {
        let (_, cert) = x509_parser::parse_x509_certificate(der).unwrap();
        cert.validity().not_after.timestamp() - cert.validity().not_before.timestamp()
    }

    #[test]
    fn node_leaves_default_to_one_year() {
        let hierarchy = generate_ca_hierarchy("test", b"ikm").unwrap();
        let (issued, _, _) = issue_node_cert(
            "node-01",
            SerialNumber(10),
            &hierarchy.node.signing_keypair,
            &hierarchy.node.certificate_params,
        )
        .unwrap();
        let (csr_der, _) = create_node_csr("node-02").unwrap();
        let (signed, _) = sign_node_csr(
            &csr_der,
            "node-02",
            SerialNumber(11),
            NODE_LEAF_LIFETIME,
            &hierarchy.node.signing_keypair,
            &hierarchy.node.certificate_params,
            None,
        )
        .unwrap();
        // The backdated start may be clamped to the Node CA's own start; the
        // end is still one year from issue.
        let year = NODE_LEAF_LIFETIME.as_secs() as i64;
        for der in [&issued, &signed] {
            let window = signed_window_secs(der);
            assert!(
                (year..=year + CLOCK_SKEW_BACKDATE.as_secs() as i64).contains(&window),
                "{window}"
            );
        }
    }

    #[test]
    fn signed_node_csr_honours_a_shortened_lifetime() {
        let hierarchy = generate_ca_hierarchy("test", b"ikm").unwrap();
        let (csr_der, _) = create_node_csr("node-02").unwrap();
        let (signed, _) = sign_node_csr(
            &csr_der,
            "node-02",
            SerialNumber(11),
            Duration::from_secs(3600),
            &hierarchy.node.signing_keypair,
            &hierarchy.node.certificate_params,
            None,
        )
        .unwrap();
        let (_, cert) = x509_parser::parse_x509_certificate(&signed).unwrap();
        let now = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let not_after = cert.validity().not_after.timestamp();
        assert!(
            (now + 3595..=now + 3600).contains(&not_after),
            "an hour-long override must end an hour from issue: {not_after} vs {now}"
        );
    }

    /// The raw DER of a certificate's issuer name and its subject name.
    fn raw_issuer_and_subject(der: &[u8]) -> (Vec<u8>, Vec<u8>) {
        let (_, cert) = x509_parser::parse_x509_certificate(der).unwrap();
        (
            cert.issuer().as_raw().to_vec(),
            cert.subject().as_raw().to_vec(),
        )
    }

    /// Verify `leaf` the way a TLS client does: rustls's webpki verifier,
    /// trusting only `root`, with `intermediate` presented alongside.
    fn webpki_accepts(leaf: &[u8], intermediate: &[u8], root: &[u8], name: &str) {
        use rustls::client::danger::ServerCertVerifier;
        use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
        let mut roots = rustls::RootCertStore::empty();
        roots.add(CertificateDer::from(root.to_vec())).unwrap();
        let verifier = rustls::client::WebPkiServerVerifier::builder_with_provider(
            std::sync::Arc::new(roots),
            std::sync::Arc::new(crate::tls_provider::ring()),
        )
        .build()
        .unwrap();
        verifier
            .verify_server_cert(
                &CertificateDer::from(leaf.to_vec()),
                &[CertificateDer::from(intermediate.to_vec())],
                &ServerName::try_from(name.to_string()).unwrap(),
                &[],
                UnixTime::now(),
            )
            .unwrap();
    }

    #[test]
    fn a_leaf_signed_with_issuer_params_rebuilt_from_the_ca_der_chains_to_that_ca() {
        // Joining, workload signing and ingress all rebuild the issuer from
        // the stored CA certificate rather than from the params that made
        // it. The leaf's issuer name must be the CA's subject byte for byte,
        // or path building in a TLS verifier quietly fails.
        let hierarchy = generate_ca_hierarchy("rebuilt", b"ikm").unwrap();
        let ca_der = &hierarchy.node.ca.certificate_der;
        let params = issuer_params_from_der(ca_der).unwrap();

        let (leaf, _, _) = issue_node_cert(
            "node-rebuilt",
            SerialNumber(50),
            &hierarchy.node.signing_keypair,
            &params,
        )
        .unwrap();

        let (leaf_issuer, _) = raw_issuer_and_subject(&leaf);
        let (_, ca_subject) = raw_issuer_and_subject(ca_der);
        assert_eq!(leaf_issuer, ca_subject, "issuer name must match exactly");

        cert::validate_chain(&leaf, ca_der, &hierarchy.root.ca.certificate_der).unwrap();
        webpki_accepts(
            &leaf,
            ca_der,
            &hierarchy.root.ca.certificate_der,
            "node-rebuilt",
        );
    }

    #[test]
    fn issuer_params_rebuilt_from_the_ca_der_keep_the_signed_validity_window() {
        let hierarchy = generate_ca_hierarchy("rebuilt", b"ikm").unwrap();
        let params = issuer_params_from_der(&hierarchy.ingress.ca.certificate_der).unwrap();
        let (_, ca) =
            x509_parser::parse_x509_certificate(&hierarchy.ingress.ca.certificate_der).unwrap();
        assert_eq!(
            params.not_before.unix_timestamp(),
            ca.validity().not_before.timestamp()
        );
        assert_eq!(
            params.not_after.unix_timestamp(),
            ca.validity().not_after.timestamp()
        );
    }

    #[test]
    fn issuer_params_from_bytes_that_are_not_a_certificate_are_refused() {
        assert!(matches!(
            issuer_params_from_der(b"not a certificate"),
            Err(CaError::InvalidInput(_))
        ));
    }

    #[test]
    fn every_issuing_path_produces_leaves_a_tls_verifier_accepts() {
        // rcgen 0.14 replaced "self-sign the issuer params, then pass the
        // certificate and key" with an `Issuer`. Prove each issuing path still
        // yields a chain rustls accepts, from both freshly generated and
        // stored-CA issuer params.
        let hierarchy = generate_ca_hierarchy("paths", b"ikm").unwrap();
        let root = &hierarchy.root.ca.certificate_der;
        let node_ca = &hierarchy.node.ca.certificate_der;
        let ingress_ca = &hierarchy.ingress.ca.certificate_der;
        let stored_node = issuer_params_from_der(node_ca).unwrap();

        for params in [&hierarchy.node.certificate_params, &stored_node] {
            let (issued, _, _) = issue_node_cert(
                "node-a",
                SerialNumber(60),
                &hierarchy.node.signing_keypair,
                params,
            )
            .unwrap();
            webpki_accepts(&issued, node_ca, root, "node-a");

            let (csr, _) = create_node_csr("node-b").unwrap();
            let (signed, _) = sign_node_csr(
                &csr,
                "node-b",
                SerialNumber(61),
                NODE_LEAF_LIFETIME,
                &hierarchy.node.signing_keypair,
                params,
                None,
            )
            .unwrap();
            webpki_accepts(&signed, node_ca, root, "node-b");
        }

        let (ingress, _) = issue_ingress_leaf_cert(
            "app.example.com",
            Duration::from_secs(3600),
            &[],
            &hierarchy.ingress.signing_keypair,
            &issuer_params_from_der(ingress_ca).unwrap(),
        )
        .unwrap();
        webpki_accepts(&ingress, ingress_ca, root, "app.example.com");
    }

    #[test]
    fn every_intermediate_names_the_root_by_key_identifier() {
        // Strict verifiers (OpenSSL's X509_STRICT, Python 3.13's default
        // `ssl` context) refuse a non-root certificate without an authority
        // key identifier (#1497).
        let hierarchy = generate_ca_hierarchy("aki", b"ikm").unwrap();
        let root = &hierarchy.root.ca.certificate_der;
        for intermediate in [&hierarchy.node, &hierarchy.workload, &hierarchy.ingress] {
            assert_names_issuer_by_key(&intermediate.ca.certificate_der, root);
        }

        // `relish ca rotate` signs with a root rebuilt from its stored DER.
        let (csr, _) = create_intermediate_csr(CaRole::Node, b"ikm").unwrap();
        let rotated = sign_intermediate_csr(
            &csr,
            CaRole::Node,
            "aki",
            SerialNumber(42),
            &hierarchy.root.private_key_der,
            root,
        )
        .unwrap();
        assert_names_issuer_by_key(&rotated, root);
    }

    #[test]
    fn every_leaf_names_its_issuing_ca_by_key_identifier() {
        let ikm = b"ikm";
        let hierarchy = generate_ca_hierarchy("aki", ikm).unwrap();
        let node_ca = &hierarchy.node.ca.certificate_der;
        let ingress_ca = &hierarchy.ingress.ca.certificate_der;

        // Fresh params from `relish init`, params rebuilt from the stored
        // DER, and the key and params a restarted node unwraps from state.
        let stored_node = issuer_params_from_der(node_ca).unwrap();
        let (restarted_key, restarted_node) = ca_signing_material(&hierarchy.node.ca, ikm).unwrap();
        let issuers = [
            (
                &hierarchy.node.signing_keypair,
                &hierarchy.node.certificate_params,
            ),
            (&hierarchy.node.signing_keypair, &stored_node),
            (&restarted_key, &restarted_node),
        ];
        for (keypair, params) in issuers {
            let (issued, _, _) =
                issue_node_cert("node-a", SerialNumber(60), keypair, params).unwrap();
            assert_names_issuer_by_key(&issued, node_ca);

            let (csr, _) = create_node_csr("node-b").unwrap();
            let (signed, _) = sign_node_csr(
                &csr,
                "node-b",
                SerialNumber(61),
                NODE_LEAF_LIFETIME,
                keypair,
                params,
                None,
            )
            .unwrap();
            assert_names_issuer_by_key(&signed, node_ca);

            let (api, _, _) = issue_end_entity_cert(
                "api.example",
                SerialNumber(62),
                Duration::from_secs(3600),
                &[],
                &[ExtendedKeyUsagePurpose::ServerAuth],
                keypair,
                params,
            )
            .unwrap();
            assert_names_issuer_by_key(&api, node_ca);
        }

        let (ingress_key, ingress_params) =
            ca_signing_material(&hierarchy.ingress.ca, ikm).unwrap();
        let (ingress, _) = issue_ingress_leaf_cert(
            "app.example.com",
            Duration::from_secs(3600),
            &[],
            &ingress_key,
            &ingress_params,
        )
        .unwrap();
        assert_names_issuer_by_key(&ingress, ingress_ca);
    }

    #[test]
    fn leaves_from_a_rotated_intermediate_name_the_new_key_not_the_old_one() {
        let ikm = b"ikm";
        let hierarchy = generate_ca_hierarchy("aki", ikm).unwrap();
        let (csr, wrapped) = create_intermediate_csr(CaRole::Node, ikm).unwrap();
        let rotated_der = sign_intermediate_csr(
            &csr,
            CaRole::Node,
            "aki",
            SerialNumber(42),
            &hierarchy.root.private_key_der,
            &hierarchy.root.ca.certificate_der,
        )
        .unwrap();
        let rotated = CertificateAuthority {
            role: CaRole::Node,
            certificate_der: rotated_der.clone(),
            private_key_wrapped: Some(wrapped),
            serial: SerialNumber(42),
            not_before: SystemTime::now(),
            not_after: SystemTime::now(),
            issuer_serial: Some(SerialNumber(1)),
            generation: 1,
            state: CaState::Active,
        };
        let (keypair, params) = ca_signing_material(&rotated, ikm).unwrap();
        let (leaf, _, _) = issue_node_cert("node-a", SerialNumber(43), &keypair, &params).unwrap();

        assert_names_issuer_by_key(&leaf, &rotated_der);
        let (old_ski, _) = key_identifiers(&hierarchy.node.ca.certificate_der);
        let (_, leaf_aki) = key_identifiers(&leaf);
        assert_ne!(leaf_aki, old_ski);
        cert::validate_chain(&leaf, &rotated_der, &hierarchy.root.ca.certificate_der).unwrap();
    }
}
