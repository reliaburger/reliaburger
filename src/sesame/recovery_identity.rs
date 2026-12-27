//! Recovery identities: how the first machine of a cluster that lost every
//! machine becomes a member again (#3308).
//!
//! A new machine normally gets its node identity from a running member, with
//! a join token. When every machine is gone there's no member to ask. The
//! operator still holds two things no node does: the root CA backup and its
//! secret. `relish council recovery-identity` opens the backup on the
//! operator's own machine and signs a *recovery identity* with the root key:
//! a short-lived certificate and key naming one node. The root backup never
//! goes near a node.
//!
//! A recovery identity is deliberately not a node identity:
//!
//! - The root signs it directly. Every node verifier anchors on the Node CAs
//!   (PKI2), so no member of any cluster accepts it on its internal
//!   transports, and `identity_store` refuses it as a node's identity.
//! - It names its node with a `urn:reliaburger:recovery-identity:` URI, not
//!   the `spiffe://reliaburger/node/` one, so `relish`'s cluster verifier,
//!   which anchors on the root, doesn't take it for a node either.
//! - It carries no DNS or IP name, so no client checking hostnames accepts
//!   it as a server.
//!
//! The one thing that accepts it is `relish council recover
//! --recovery-identity`, which [`exchange`]s it, offline, for an ordinary
//! node leaf from the Node CA in the restored state: it checks the root in
//! that state signed it, refuses it once the state records it as used, and
//! records the use by revoking its serial, so the recovered cluster's CRL
//! says a recovery identity was spent and a later recovery from a newer
//! backup can't spend it again.

use std::time::{Duration, SystemTime};

use rcgen::{
    CertificateParams, DistinguishedName, DnType, IsCa, KeyPair, KeyUsagePurpose, SanType,
    SerialNumber as RcgenSerial,
};

use super::ca;
use super::cert;
use super::identity_store::{self, NodeIdentity};
use super::root_backup::RootBackup;
use super::trust::TrustSet;
use super::types::{CaRole, CrlEntry, SecurityState, SerialNumber};

/// The URI a recovery identity names its node with, followed by the node id.
pub const RECOVERY_URI_PREFIX: &str = "urn:reliaburger:recovery-identity:";

/// How long a recovery identity lasts unless the operator asks otherwise.
pub const DEFAULT_LIFETIME: Duration = Duration::from_secs(24 * 3600);

/// The shortest lifetime accepted: enough to copy the file to a machine.
pub const MIN_LIFETIME: Duration = Duration::from_secs(60);

/// The longest lifetime accepted. A recovery identity is for one bad day,
/// not a credential to keep.
pub const MAX_LIFETIME: Duration = Duration::from_secs(7 * 24 * 3600);

/// Recovery serials are random in `[2^62, 2^63)`, far above anything the
/// council's counter hands out, so the CRL entry that records a use can
/// never revoke an ordinary certificate.
const SERIAL_FLOOR: u64 = 1 << 62;

/// Errors from minting, reading or exchanging a recovery identity.
#[derive(Debug, thiserror::Error)]
pub enum RecoveryIdentityError {
    #[error("{0}")]
    InvalidNodeId(&'static str),

    #[error("a recovery identity lasts between 1 minute and 7 days")]
    InvalidLifetime,

    #[error("the root CA backup can't sign: {0}")]
    RootUnusable(String),

    #[error("failed to sign the recovery identity: {0}")]
    SignFailed(String),

    #[error("not a recovery identity file: {0}")]
    Malformed(String),

    #[error("the recovery identity's key doesn't match its certificate")]
    KeyMismatch,

    #[error("the recovery identity was signed by {issuer}, not this cluster's root {expected}")]
    ForeignRoot { expected: String, issuer: String },

    #[error(
        "the recovery identity expired; mint a new one with `relish council recovery-identity`"
    )]
    Expired,

    #[error("the recovery identity isn't valid yet: check this machine's clock")]
    NotYetValid,

    #[error(
        "the recovery identity with serial {serial} was already used to recover this cluster; \
         mint a new one"
    )]
    AlreadyUsed { serial: SerialNumber },

    #[error("node {0} was decommissioned; a recovery identity can't bring it back")]
    Retired(String),

    #[error(
        "node {node_id} would share a Raft id with node {existing}, which has been part of this \
         cluster; choose another name"
    )]
    RaftIdCollision { node_id: String, existing: String },

    #[error("the restored state has no {0}")]
    MissingCa(&'static str),

    #[error("failed to issue the node's certificate: {0}")]
    IssueFailed(String),
}

/// A recovery identity: a root-signed certificate naming one node, and its
/// private key.
#[derive(Clone)]
pub struct RecoveryIdentity {
    /// The node it lets a new machine become.
    pub node_id: String,
    /// Its serial: random, in `[2^62, 2^63)`.
    pub serial: SerialNumber,
    /// The certificate, DER.
    pub certificate_der: Vec<u8>,
    /// The private key, PKCS#8 DER.
    pub private_key_der: Vec<u8>,
}

// A derived `Debug` would print the private key.
impl std::fmt::Debug for RecoveryIdentity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RecoveryIdentity")
            .field("node_id", &self.node_id)
            .field("serial", &self.serial)
            .field("private_key_der", &"<redacted>")
            .finish_non_exhaustive()
    }
}

/// Sign a recovery identity for `node_id` with the root key in `backup`,
/// lasting `lifetime` from now (clamped to the root's own expiry).
///
/// The caller has opened the backup with the operator's secret. Nothing
/// here touches a cluster or a node.
pub fn mint(
    backup: &RootBackup,
    node_id: &str,
    lifetime: Duration,
) -> Result<RecoveryIdentity, RecoveryIdentityError> {
    crate::cluster::retirement::validate_node_id(node_id)
        .map_err(RecoveryIdentityError::InvalidNodeId)?;
    if !(MIN_LIFETIME..=MAX_LIFETIME).contains(&lifetime) {
        return Err(RecoveryIdentityError::InvalidLifetime);
    }
    let root_der = backup
        .certificate_der()
        .map_err(|e| RecoveryIdentityError::RootUnusable(e.to_string()))?;
    let root_key_der = backup
        .private_key_der()
        .map_err(|e| RecoveryIdentityError::RootUnusable(e.to_string()))?;
    let root_key = rustls::pki_types::PrivateKeyDer::try_from(root_key_der)
        .map_err(|e| RecoveryIdentityError::RootUnusable(e.to_string()))?;
    let root_keypair = KeyPair::from_der_and_sign_algo(&root_key, &rcgen::PKCS_ECDSA_P256_SHA256)
        .map_err(|e| RecoveryIdentityError::RootUnusable(e.to_string()))?;
    let root_params = ca::issuer_params_from_der(&root_der)
        .map_err(|e| RecoveryIdentityError::RootUnusable(e.to_string()))?;

    let serial = random_serial()?;
    let mut params = CertificateParams::default();
    let mut name = DistinguishedName::new();
    name.push(
        DnType::CommonName,
        format!("Reliaburger recovery identity for {node_id}"),
    );
    params.distinguished_name = name;
    // `CA:FALSE`, stated: this can never sign anything.
    params.is_ca = IsCa::ExplicitNoCa;
    params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    params.serial_number = Some(RcgenSerial::from_slice(&serial.0.to_be_bytes()));
    let uri = format!("{RECOVERY_URI_PREFIX}{node_id}")
        .try_into()
        .map_err(|e: rcgen::Error| RecoveryIdentityError::SignFailed(e.to_string()))?;
    params.subject_alt_names = vec![SanType::URI(uri)];
    ca::set_validity(&mut params, lifetime)
        .and_then(|()| ca::bound_leaf_validity(&mut params, &root_params))
        .map_err(|e| RecoveryIdentityError::SignFailed(e.to_string()))?;

    let key = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)
        .map_err(|e| RecoveryIdentityError::SignFailed(e.to_string()))?;
    let certificate = ca::sign_as_issuer(params, &key, &root_params, &root_keypair)
        .map_err(|e| RecoveryIdentityError::SignFailed(e.to_string()))?;
    Ok(RecoveryIdentity {
        node_id: node_id.to_string(),
        serial,
        certificate_der: certificate.der().to_vec(),
        private_key_der: key.serialize_der(),
    })
}

fn random_serial() -> Result<SerialNumber, RecoveryIdentityError> {
    let bytes: [u8; 8] = super::crypto::random_bytes()
        .map_err(|e| RecoveryIdentityError::SignFailed(e.to_string()))?;
    Ok(SerialNumber(
        SERIAL_FLOOR | (u64::from_be_bytes(bytes) & (SERIAL_FLOOR - 1)),
    ))
}

impl RecoveryIdentity {
    /// The file `relish council recovery-identity` writes: the certificate
    /// then the key, PEM.
    pub fn to_pem(&self) -> String {
        let certificate = pem::Pem::new("CERTIFICATE", self.certificate_der.clone());
        let key = pem::Pem::new("PRIVATE KEY", self.private_key_der.clone());
        format!("{}{}", pem::encode(&certificate), pem::encode(&key))
    }

    /// Read a recovery identity file back. It must hold exactly one
    /// certificate and its key, and the certificate must be shaped like a
    /// recovery identity. Who signed it is [`exchange`]'s question.
    pub fn from_pem(text: &str) -> Result<Self, RecoveryIdentityError> {
        let blocks = pem::parse_many(text)
            .map_err(|e| RecoveryIdentityError::Malformed(format!("not PEM: {e}")))?;
        let only = |tag: &str| -> Result<Vec<u8>, RecoveryIdentityError> {
            let mut found = blocks.iter().filter(|block| block.tag() == tag);
            match (found.next(), found.next()) {
                (Some(block), None) => Ok(block.contents().to_vec()),
                _ => Err(RecoveryIdentityError::Malformed(format!(
                    "expected exactly one {tag} block"
                ))),
            }
        };
        let certificate_der = only("CERTIFICATE")?;
        let private_key_der = only("PRIVATE KEY")?;
        let node_id = recovery_node_id(&certificate_der)?;
        check_key_matches(&certificate_der, &private_key_der)?;
        let serial = cert::serial_from_der(&certificate_der)
            .map_err(|e| RecoveryIdentityError::Malformed(e.to_string()))?;
        Ok(Self {
            node_id,
            serial,
            certificate_der,
            private_key_der,
        })
    }

    /// The `sha256:` fingerprint of the certificate, for the audit record.
    pub fn fingerprint(&self) -> String {
        identity_store::root_ca_fingerprint(&self.certificate_der)
    }
}

/// The node a recovery identity names: exactly one recovery URI, a valid
/// node id, and no node URI, DNS or IP name besides.
fn recovery_node_id(certificate_der: &[u8]) -> Result<String, RecoveryIdentityError> {
    use x509_parser::extensions::GeneralName;
    let (_, certificate) = x509_parser::parse_x509_certificate(certificate_der)
        .map_err(|e| RecoveryIdentityError::Malformed(format!("certificate: {e}")))?;
    let names = certificate
        .subject_alternative_name()
        .map_err(|e| RecoveryIdentityError::Malformed(format!("names: {e}")))?
        .map(|extension| extension.value.general_names.clone())
        .unwrap_or_default();
    let mut nodes = Vec::new();
    for name in &names {
        match name {
            GeneralName::URI(uri) => match uri.strip_prefix(RECOVERY_URI_PREFIX) {
                Some(node_id) => nodes.push(node_id.to_string()),
                None => {
                    return Err(RecoveryIdentityError::Malformed(format!(
                        "it names {uri}, which a recovery identity never does"
                    )));
                }
            },
            other => {
                return Err(RecoveryIdentityError::Malformed(format!(
                    "it carries the name {other:?}, which a recovery identity never does"
                )));
            }
        }
    }
    let [node_id] = nodes.as_slice() else {
        return Err(RecoveryIdentityError::Malformed(
            "it must name exactly one node".into(),
        ));
    };
    crate::cluster::retirement::validate_node_id(node_id)
        .map_err(RecoveryIdentityError::InvalidNodeId)?;
    Ok(node_id.clone())
}

fn check_key_matches(
    certificate_der: &[u8],
    private_key_der: &[u8],
) -> Result<(), RecoveryIdentityError> {
    let key = rustls::pki_types::PrivateKeyDer::try_from(private_key_der.to_vec())
        .map_err(|e| RecoveryIdentityError::Malformed(format!("private key: {e}")))?;
    let signing_key = rustls::crypto::ring::sign::any_supported_type(&key)
        .map_err(|e| RecoveryIdentityError::Malformed(format!("private key: {e}")))?;
    rustls::sign::CertifiedKey::new(
        vec![rustls::pki_types::CertificateDer::from(
            certificate_der.to_vec(),
        )],
        signing_key,
    )
    .keys_match()
    .map_err(|_| RecoveryIdentityError::KeyMismatch)
}

/// What [`exchange`] issued.
#[derive(Debug)]
pub struct RecoveredNode {
    /// The node's identity: a fresh key, and a leaf from the Node CA.
    pub identity: NodeIdentity,
    /// The serial of the leaf an earlier machine of the same name held, now
    /// revoked.
    pub replaced_serial: Option<SerialNumber>,
}

/// Exchange a recovery identity for an ordinary node identity, offline,
/// against a council state restored from a backup.
///
/// Refuses a recovery identity that a root other than one `state` trusts
/// signed, one outside its validity at `now`, one `state` already records
/// as used, and a node name the cluster has decommissioned or whose Raft id
/// another node holds. On success it changes `state` the way a join would
/// (the serial, the node's leaf record), revokes the leaf any earlier
/// machine of that name held, and revokes the recovery identity's own serial,
/// which is the cluster's durable record that it was spent.
pub fn exchange(
    state: &mut SecurityState,
    recovery: &RecoveryIdentity,
    wrapping_ikm: &[u8],
    now: SystemTime,
) -> Result<RecoveredNode, RecoveryIdentityError> {
    let root_der = trusted_signer(state, &recovery.certificate_der)?;
    match cert::check_validity_at(&recovery.certificate_der, now) {
        Ok(()) => {}
        Err(cert::CertError::Expired) => return Err(RecoveryIdentityError::Expired),
        Err(cert::CertError::NotYetValid) => return Err(RecoveryIdentityError::NotYetValid),
        Err(error) => return Err(RecoveryIdentityError::Malformed(error.to_string())),
    }
    if state
        .crl
        .entries
        .iter()
        .any(|entry| entry.serial == recovery.serial)
    {
        return Err(RecoveryIdentityError::AlreadyUsed {
            serial: recovery.serial,
        });
    }
    let node_id = recovery.node_id.as_str();
    if state.crl.retired_nodes.contains_key(node_id) {
        return Err(RecoveryIdentityError::Retired(node_id.to_string()));
    }
    if let Some(existing) = super::join::raft_id_taken_by(state, node_id) {
        return Err(RecoveryIdentityError::RaftIdCollision {
            node_id: node_id.to_string(),
            existing: existing.to_string(),
        });
    }

    let node_ca = state
        .active_ca(CaRole::Node)
        .ok_or(RecoveryIdentityError::MissingCa("Node CA"))?
        .clone();
    let (ca_keypair, ca_params) = ca::ca_signing_material(&node_ca, wrapping_ikm)
        .map_err(|e| RecoveryIdentityError::IssueFailed(e.to_string()))?;
    // A fresh key, made here: the node's long-lived key never travels. The
    // recovery identity's key only proved the file was whole.
    let (csr_der, private_key_der) = ca::create_node_csr(node_id)
        .map_err(|e| RecoveryIdentityError::IssueFailed(e.to_string()))?;
    let serial = state.next_serial;
    let (certificate_der, serial) = ca::sign_node_csr(
        &csr_der,
        node_id,
        SerialNumber(serial),
        ca::NODE_LEAF_LIFETIME,
        &ca_keypair,
        &ca_params,
        None,
    )
    .map_err(|e| RecoveryIdentityError::IssueFailed(e.to_string()))?;
    let trust = TrustSet::from_state(state).ok_or(RecoveryIdentityError::MissingCa("trust set"))?;
    let identity = identity_store::validate_identity(NodeIdentity {
        node_id: node_id.to_string(),
        certificate_der,
        private_key_der,
        serial,
        ca_generation: node_ca.generation,
        node_ca_der: node_ca.certificate_der.clone(),
        root_ca_der: root_der,
        trust,
        not_before: now,
        not_after: now,
    })
    .map_err(|e| RecoveryIdentityError::IssueFailed(e.to_string()))?;

    state.next_serial += 1;
    // A new machine: it trusts and holds a leaf from the active Node CA, as
    // a joiner does. Dropping the old record first makes `record_node_leaf`
    // see it that way rather than carry the dead machine's acknowledgements.
    let replaced_serial = state.node_leaves.remove(node_id).map(|leaf| leaf.serial);
    super::ca_rotation::record_node_leaf(state, node_id, serial.0);
    if let Some(old) = replaced_serial {
        state.crl.entries.push(CrlEntry {
            serial: old,
            issuer: CaRole::Node,
            revoked_at: now,
            reason: format!("{node_id}'s machine was replaced with a recovery identity"),
            // No leaf outlives the default lifetime: an override only shortens it.
            expires_at: Some(now + ca::NODE_LEAF_LIFETIME),
        });
    }
    state.crl.entries.push(CrlEntry {
        serial: recovery.serial,
        issuer: CaRole::Root,
        revoked_at: now,
        reason: format!("recovery identity for {node_id} used to recover the cluster"),
        expires_at: not_after(&recovery.certificate_der),
    });
    state.crl.version += 1;
    state.crl.updated_at = now;
    Ok(RecoveredNode {
        identity,
        replaced_serial,
    })
}

/// The root in `state` that signed `certificate_der`, or why none did.
fn trusted_signer(
    state: &SecurityState,
    certificate_der: &[u8],
) -> Result<Vec<u8>, RecoveryIdentityError> {
    let roots = state.trusted_cas(CaRole::Root);
    if roots.is_empty() {
        return Err(RecoveryIdentityError::MissingCa("root CA"));
    }
    for root in &roots {
        if cert::verify_signature(certificate_der, &root.certificate_der)
            .and_then(|()| cert::check_issuer_binding(certificate_der, &root.certificate_der))
            .is_ok()
        {
            return Ok(root.certificate_der.clone());
        }
    }
    Err(RecoveryIdentityError::ForeignRoot {
        expected: identity_store::root_ca_fingerprint(&roots[0].certificate_der),
        issuer: issuer_name(certificate_der),
    })
}

fn not_after(certificate_der: &[u8]) -> Option<SystemTime> {
    let (_, certificate) = x509_parser::parse_x509_certificate(certificate_der).ok()?;
    let seconds = u64::try_from(certificate.validity().not_after.timestamp()).ok()?;
    SystemTime::UNIX_EPOCH.checked_add(Duration::from_secs(seconds))
}

fn issuer_name(certificate_der: &[u8]) -> String {
    x509_parser::parse_x509_certificate(certificate_der)
        .map(|(_, certificate)| certificate.issuer().to_string())
        .unwrap_or_else(|_| "an unreadable issuer".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    const IKM: [u8; 32] = [7; 32];

    struct Cluster {
        backup: RootBackup,
        state: SecurityState,
    }

    fn cluster(name: &str) -> Cluster {
        let init = crate::sesame::init::initialize_cluster(name, "node-01").unwrap();
        // The tests unwrap the Node CA with `IKM`, so rebuild the state's
        // hierarchy under it.
        let hierarchy = ca::generate_ca_hierarchy(name, &IKM).unwrap();
        let backup = RootBackup::new(
            name,
            &hierarchy.root.ca.certificate_der,
            &hierarchy.root.private_key_der,
            SystemTime::now(),
        )
        .unwrap();
        let mut state = init.security_state;
        state.certificate_authorities = vec![
            crate::sesame::types::CertificateAuthority {
                private_key_wrapped: None,
                ..hierarchy.root.ca.clone()
            },
            hierarchy.node.ca.clone(),
            hierarchy.workload.ca.clone(),
            hierarchy.ingress.ca.clone(),
        ];
        Cluster { backup, state }
    }

    fn mint_for(cluster: &Cluster, node: &str) -> RecoveryIdentity {
        mint(&cluster.backup, node, DEFAULT_LIFETIME).unwrap()
    }

    #[test]
    fn a_recovery_identity_is_exchanged_for_a_node_leaf_from_the_node_ca() {
        let mut cluster = cluster("recover");
        let recovery = mint_for(&cluster, "node-04");
        let next = cluster.state.next_serial;

        let recovered = exchange(&mut cluster.state, &recovery, &IKM, SystemTime::now()).unwrap();

        let identity = &recovered.identity;
        assert_eq!(identity.node_id, "node-04");
        assert_eq!(identity.serial, SerialNumber(next));
        let node_ca = cluster.state.active_ca(CaRole::Node).unwrap();
        cert::validate_chain(
            &identity.certificate_der,
            &node_ca.certificate_der,
            &identity.root_ca_der,
        )
        .unwrap();
        assert!(
            identity
                .trust
                .validate_node_leaf(&identity.certificate_der)
                .is_ok()
        );
        assert_ne!(
            identity.private_key_der, recovery.private_key_der,
            "the node's key is made where the exchange runs"
        );
        assert_eq!(cluster.state.next_serial, next + 1);
        assert_eq!(
            cluster.state.node_leaves["node-04"].serial,
            SerialNumber(next)
        );
        assert_eq!(recovered.replaced_serial, None);
        let recorded = cluster
            .state
            .crl
            .entries
            .iter()
            .find(|entry| entry.serial == recovery.serial)
            .expect("the use is recorded");
        assert_eq!(recorded.issuer, CaRole::Root);
    }

    #[test]
    fn the_saved_identity_loads_as_a_node_identity() {
        let mut cluster = cluster("recover-save");
        let recovery = mint_for(&cluster, "node-01");
        let recovered = exchange(&mut cluster.state, &recovery, &IKM, SystemTime::now()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        identity_store::save(dir.path(), &recovered.identity).unwrap();
        let loaded = identity_store::load(dir.path()).unwrap().unwrap();
        assert_eq!(loaded.node_id, "node-01");
    }

    #[test]
    fn taking_a_dead_nodes_name_revokes_its_old_leaf() {
        let mut cluster = cluster("recover-name");
        let old = cluster.state.node_leaves["node-01"].serial;
        let recovery = mint_for(&cluster, "node-01");

        let recovered = exchange(&mut cluster.state, &recovery, &IKM, SystemTime::now()).unwrap();

        assert_eq!(recovered.replaced_serial, Some(old));
        assert!(cert::check_crl(old, &cluster.state.crl).is_err());
        assert!(cert::check_crl(recovered.identity.serial, &cluster.state.crl).is_ok());
    }

    #[test]
    fn a_recovery_identity_round_trips_through_its_file() {
        let cluster = cluster("recover-file");
        let recovery = mint_for(&cluster, "node-01");
        let read = RecoveryIdentity::from_pem(&recovery.to_pem()).unwrap();
        assert_eq!(read.node_id, "node-01");
        assert_eq!(read.serial, recovery.serial);
        assert!(read.serial.0 >= SERIAL_FLOOR && read.serial.0 < 1 << 63);
        assert_eq!(read.certificate_der, recovery.certificate_der);
    }

    #[test]
    fn a_file_without_its_key_or_with_another_key_is_refused() {
        let cluster = cluster("recover-key");
        let recovery = mint_for(&cluster, "node-01");
        let certificate_only = pem::encode(&pem::Pem::new(
            "CERTIFICATE",
            recovery.certificate_der.clone(),
        ));
        assert!(matches!(
            RecoveryIdentity::from_pem(&certificate_only),
            Err(RecoveryIdentityError::Malformed(_))
        ));
        let other = mint_for(&cluster, "node-01");
        let swapped = RecoveryIdentity {
            private_key_der: other.private_key_der,
            ..recovery
        };
        assert!(matches!(
            RecoveryIdentity::from_pem(&swapped.to_pem()),
            Err(RecoveryIdentityError::KeyMismatch)
        ));
    }

    #[test]
    fn a_node_leaf_is_not_a_recovery_identity() {
        let cluster = cluster("recover-leaf");
        let hierarchy = ca::generate_ca_hierarchy("recover-leaf", &IKM).unwrap();
        let (leaf, key, _) = ca::issue_node_cert(
            "node-01",
            SerialNumber(9),
            &hierarchy.node.signing_keypair,
            &hierarchy.node.certificate_params,
        )
        .unwrap();
        let file = format!(
            "{}{}",
            pem::encode(&pem::Pem::new("CERTIFICATE", leaf)),
            pem::encode(&pem::Pem::new("PRIVATE KEY", key))
        );
        assert!(matches!(
            RecoveryIdentity::from_pem(&file),
            Err(RecoveryIdentityError::Malformed(_))
        ));
        drop(cluster);
    }

    #[test]
    fn another_clusters_recovery_identity_is_refused() {
        let mut ours = cluster("ours");
        let theirs = cluster("theirs");
        let recovery = mint_for(&theirs, "node-01");
        let before = ours.state.clone();

        let refused = exchange(&mut ours.state, &recovery, &IKM, SystemTime::now()).unwrap_err();

        assert!(
            matches!(refused, RecoveryIdentityError::ForeignRoot { .. }),
            "{refused}"
        );
        assert_eq!(ours.state, before, "a refusal changes nothing");
    }

    #[test]
    fn an_expired_or_future_recovery_identity_is_refused() {
        let mut cluster = cluster("recover-time");
        let recovery = mint(&cluster.backup, "node-01", MIN_LIFETIME).unwrap();
        let later = SystemTime::now() + Duration::from_secs(3600);
        assert!(matches!(
            exchange(&mut cluster.state, &recovery, &IKM, later),
            Err(RecoveryIdentityError::Expired)
        ));
        let earlier = SystemTime::now() - Duration::from_secs(3600);
        assert!(matches!(
            exchange(&mut cluster.state, &recovery, &IKM, earlier),
            Err(RecoveryIdentityError::NotYetValid)
        ));
    }

    #[test]
    fn a_recovery_identity_is_spent_once_per_state() {
        let mut cluster = cluster("recover-once");
        let recovery = mint_for(&cluster, "node-01");
        exchange(&mut cluster.state, &recovery, &IKM, SystemTime::now()).unwrap();
        assert!(matches!(
            exchange(&mut cluster.state, &recovery, &IKM, SystemTime::now()),
            Err(RecoveryIdentityError::AlreadyUsed { .. })
        ));
    }

    #[test]
    fn a_decommissioned_node_cant_be_recovered() {
        let mut cluster = cluster("recover-retired");
        cluster.state.crl.retired_nodes.insert(
            "node-01".into(),
            crate::cluster::retirement::NodeRetirement {
                node_id: "node-01".into(),
                retired_by: "token:admin".into(),
                reason: "machine lost".into(),
                retired_at_unix_ms: 1,
                released_placements: Default::default(),
                released_registry_writers: Default::default(),
                released_node_fault: None,
                released_endpoint_consumer: false,
            },
        );
        let recovery = mint_for(&cluster, "node-01");
        assert!(matches!(
            exchange(&mut cluster.state, &recovery, &IKM, SystemTime::now()),
            Err(RecoveryIdentityError::Retired(_))
        ));
    }

    #[test]
    fn mint_refuses_a_bad_name_or_lifetime() {
        let cluster = cluster("recover-args");
        assert!(matches!(
            mint(&cluster.backup, "Node_1", DEFAULT_LIFETIME),
            Err(RecoveryIdentityError::InvalidNodeId(_))
        ));
        assert!(matches!(
            mint(
                &cluster.backup,
                "node-01",
                MAX_LIFETIME + Duration::from_secs(1)
            ),
            Err(RecoveryIdentityError::InvalidLifetime)
        ));
    }

    /// No verifier takes a recovery identity for a node: the node verifiers
    /// anchor on Node CAs, and every verifier finds a node by its node URI,
    /// which a recovery identity doesn't carry.
    #[test]
    fn no_verifier_takes_a_recovery_identity_for_a_node() {
        let cluster = cluster("recover-tls");
        let recovery = mint_for(&cluster, "node-01");
        let leaf = rustls::pki_types::CertificateDer::from(recovery.certificate_der.clone());
        assert_eq!(crate::sesame::mtls::node_id_from_leaf(&leaf), None);
        let trust = TrustSet::from_state(&cluster.state).unwrap();
        assert!(trust.validate_node_leaf(&recovery.certificate_der).is_err());
        // It names nothing but its recovery URI: no DNS or IP name for a
        // hostname check to match.
        assert_eq!(
            recovery_node_id(&recovery.certificate_der).unwrap(),
            "node-01"
        );
    }
}
