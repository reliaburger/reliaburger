//! Cluster initialisation — generates the full CA hierarchy, age keypair,
//! and the first node's certificate.
//!
//! Called by `relish init` to bootstrap a new cluster's security state.
//!
//! The root CA's private key leaves here only inside a [`RootBackup`], which
//! the caller seals to the operator and writes off the node (#709). Nothing
//! here writes a file.

use std::path::Path;
use std::time::{Duration, SystemTime};

use super::root_backup::{RootBackup, RootBackupError};

use super::ca::{self, CaHierarchy};
use super::crypto;
use super::oidc;
use super::secret;
use super::types::{
    AgeKeyScope, CertificateAuthority, NodeCertificate, NodeLeafRecord, SecurityState, SerialNumber,
};

/// Errors from cluster initialisation.
#[derive(Debug, thiserror::Error)]
pub enum InitError {
    #[error("CA generation failed: {0}")]
    CaFailed(ca::CaError),
    #[error("secret key generation failed: {0}")]
    SecretFailed(secret::SecretError),
    #[error("crypto error: {0}")]
    CryptoFailed(crypto::CryptoError),
    #[error("failed to build the root CA backup: {0}")]
    RootBackupFailed(RootBackupError),
    #[error("OIDC keypair generation failed: {0}")]
    OidcFailed(oidc::OidcError),
}

crate::error_chain::cause_from!(
    InitError::CaFailed(ca::CaError),
    InitError::SecretFailed(secret::SecretError),
    InitError::CryptoFailed(crypto::CryptoError),
    InitError::RootBackupFailed(RootBackupError),
    InitError::OidcFailed(oidc::OidcError),
);

/// The result of initialising a new cluster.
pub struct InitResult {
    /// The security state to store in Raft.
    pub security_state: SecurityState,
    /// The first node's certificate (private key stays on this node).
    pub node_certificate: NodeCertificate,
    /// The `default` namespace's age public key (for encrypting its secrets).
    pub age_public_key: String,
    /// The cluster name.
    pub cluster_name: String,
    /// The root CA's certificate and private key, for the caller to seal to
    /// the operator with [`super::root_backup::write_backup`]. It's the only
    /// copy of the root key: no node keeps it.
    pub root_backup: RootBackup,
    /// OIDC signing key ID (for JWKS endpoint).
    pub oidc_key_id: String,
    /// Master secret (HKDF IKM) used to wrap CA and OIDC private keys.
    /// Must be persisted to a secure file. NEVER store in Raft.
    pub master_secret: [u8; 32],
}

/// Initialise a new cluster's security state.
///
/// Generates the full CA hierarchy, age keypair, and first node certificate.
/// No join token is minted: a token is bound to the one node id it may enrol
/// (M4), which init cannot know. The root CA private key comes back only in
/// [`InitResult::root_backup`].
pub fn initialize_cluster(cluster_name: &str, node_id: &str) -> Result<InitResult, InitError> {
    // Step 1: Generate a master secret for HKDF key wrapping
    let master_secret: [u8; 32] = crypto::random_bytes()?;

    // Step 2: Generate the full CA hierarchy
    let hierarchy: CaHierarchy = ca::generate_ca_hierarchy(cluster_name, &master_secret)?;

    // Step 3: Generate the age keypairs for secret encryption: the
    // cluster's, and the `default` namespace's, which exists from the start
    // and like every namespace has a key of its own (#3409).
    let (age_keypair, _age_identity) =
        secret::generate_age_keypair(AgeKeyScope::ClusterWide, &master_secret, 0)?;
    let (default_keypair, _default_identity) = secret::generate_age_keypair(
        AgeKeyScope::Namespace(super::types::DEFAULT_NAMESPACE.to_string()),
        &master_secret,
        0,
    )?;
    let age_public_key = default_keypair.public_key.clone();

    // Step 3b: Generate OIDC Ed25519 signing keypair
    let oidc_issuer = format!("https://{cluster_name}.reliaburger.dev");
    let oidc_config = oidc::generate_oidc_keypair(&oidc_issuer, &master_secret)?;
    let oidc_key_id = oidc_config.key_id.clone();

    // Step 4: The root key goes into the operator's backup, nowhere else.
    let root_backup = RootBackup::new(
        cluster_name,
        &hierarchy.root.ca.certificate_der,
        &hierarchy.root.private_key_der,
        SystemTime::now(),
    )?;

    // Step 5: Issue the first node's certificate
    let node_serial = SerialNumber(5); // Root=1, Node=2, Workload=3, Ingress=4, first node=5
    let (cert_der, key_der, serial) = ca::issue_node_cert(
        node_id,
        node_serial,
        &hierarchy.node.signing_keypair,
        &hierarchy.node.certificate_params,
    )?;

    let now = SystemTime::now();
    let node_certificate = NodeCertificate {
        node_id: node_id.to_string(),
        certificate_der: cert_der,
        private_key_der: key_der,
        serial,
        not_before: now,
        not_after: now + Duration::from_secs(365 * 24 * 3600),
        ca_generation: 0,
    };

    // No bootstrap join token: a join token is now bound to the id of the one
    // node it may enrol (M4), and init cannot know the next node's id. The
    // operator mints one after boot with `relish join-token create --node-id`.

    // Step 6: The root CA goes into Raft without its private key.
    let root_ca_wrapped = CertificateAuthority {
        private_key_wrapped: None, // Root key NOT stored in Raft
        ..hierarchy.root.ca
    };

    // Step 7: Build the security state for Raft
    let security_state = SecurityState {
        certificate_authorities: vec![
            root_ca_wrapped,
            hierarchy.node.ca,
            hierarchy.workload.ca,
            hierarchy.ingress.ca,
        ],
        age_keypairs: vec![age_keypair, default_keypair],
        api_tokens: vec![],
        join_tokens: vec![],
        next_serial: 6, // Next available serial after root(1), node(2), workload(3), ingress(4), first-node(5)
        oidc_signing_config: Some(oidc_config),
        retiring_oidc_keys: Vec::new(),
        crl: super::types::Crl::default(),
        secret_seals: std::collections::BTreeMap::new(),
        // The first node's leaf is signed here rather than through the
        // council, so record it the way an allocation would, or finalising
        // a Node CA rotation couldn't see it.
        node_leaves: std::collections::BTreeMap::from([(
            node_id.to_string(),
            NodeLeafRecord {
                serial,
                ca_generation: 0,
                trust_generation: 0,
                installed_generation: 0,
            },
        )]),
        pending_intermediates: Vec::new(),
    };

    Ok(InitResult {
        security_state,
        node_certificate,
        age_public_key,
        cluster_name: cluster_name.to_string(),
        root_backup,
        oidc_key_id,
        master_secret,
    })
}

/// Format the init output for display to the admin, naming where the root
/// CA backup went.
pub fn format_init_output(result: &InitResult, root_backup: &Path) -> String {
    let state = &result.security_state;

    // `init` makes all four CAs, so "missing" only shows for a result built
    // some other way.
    let serial = |role| {
        state
            .active_ca(role)
            .map_or_else(|| "missing".to_string(), |ca| ca.serial.to_string())
    };

    format!(
        "Cluster initialised.\n\
         \n\
         \x20 Cluster name:    {cluster}\n\
         \x20 Root CA:         serial {root_serial}\n\
         \x20 Node CA:         serial {node_serial}\n\
         \x20 Workload CA:     serial {workload_serial}\n\
         \x20 Ingress CA:      serial {ingress_serial}\n\
         \n\
         \x20 IMPORTANT: The root CA key is only in this backup:\n\
         \x20   {root_backup}\n\
         \n\
         \x20 Move it off this node and keep it offline. Losing it means a\n\
         \x20 full PKI re-bootstrap the next time a CA needs the root.\n\
         \n\
         \x20 OIDC key ID:     {oidc_kid}\n\
         \n\
         \x20 To enrol another node, start this one, then mint a token bound\n\
         \x20 to that node's id:\n\
         \x20   relish join-token create --node-id <node-id>\n",
        cluster = result.cluster_name,
        root_serial = serial(super::types::CaRole::Root),
        node_serial = serial(super::types::CaRole::Node),
        workload_serial = serial(super::types::CaRole::Workload),
        ingress_serial = serial(super::types::CaRole::Ingress),
        root_backup = root_backup.display(),
        oidc_kid = result.oidc_key_id,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initialize_cluster_generates_all_four_cas() {
        let result = initialize_cluster("test-cluster", "node-01").unwrap();

        let state = &result.security_state;
        assert_eq!(state.certificate_authorities.len(), 4);

        use super::super::types::CaRole;
        assert!(state.active_ca(CaRole::Root).is_some());
        assert!(state.active_ca(CaRole::Node).is_some());
        assert!(state.active_ca(CaRole::Workload).is_some());
        assert!(state.active_ca(CaRole::Ingress).is_some());
    }

    /// The first node's leaf never goes through the council, so init records
    /// it, or a Node CA rotation could finalise under that node's feet.
    #[test]
    fn initialize_cluster_records_the_first_node_leaf() {
        let result = initialize_cluster("test", "node-01").unwrap();
        assert_eq!(
            result.security_state.node_leaves["node-01"],
            NodeLeafRecord {
                serial: result.node_certificate.serial,
                ca_generation: 0,
                trust_generation: 0,
                installed_generation: 0,
            }
        );
    }

    #[test]
    fn initialize_cluster_root_ca_has_no_private_key() {
        let result = initialize_cluster("test", "node-01").unwrap();

        let root = result
            .security_state
            .active_ca(super::super::types::CaRole::Root)
            .unwrap();
        assert!(root.private_key_wrapped.is_none());
    }

    #[test]
    fn initialize_cluster_mints_no_bootstrap_join_token() {
        let result = initialize_cluster("test", "node-01").unwrap();

        // A join token is bound to the id of the one node it enrols (M4), and
        // init cannot know the next node's id — so it mints none. The operator
        // creates a bound token after boot with `relish join-token create`.
        assert!(result.security_state.join_tokens.is_empty());
    }

    /// The root key leaves init only in the backup, which verifies against
    /// the root certificate the cluster pins (#709).
    #[test]
    fn initialize_cluster_hands_back_the_only_copy_of_the_root_key() {
        let result = initialize_cluster("test", "node-01").unwrap();
        let root = result
            .security_state
            .active_ca(super::super::types::CaRole::Root)
            .unwrap();
        let fingerprint = super::super::identity_store::root_ca_fingerprint(&root.certificate_der);
        result
            .root_backup
            .verify(&fingerprint, SystemTime::now())
            .unwrap();
        assert!(root.private_key_wrapped.is_none());
    }

    #[test]
    fn initialize_cluster_issues_node_cert() {
        let result = initialize_cluster("test", "node-01").unwrap();

        let cert = &result.node_certificate;
        assert_eq!(cert.node_id, "node-01");
        assert!(!cert.certificate_der.is_empty());
        assert!(!cert.private_key_der.is_empty());

        // Verify the node cert chains to the Node CA
        let node_ca = result
            .security_state
            .active_ca(super::super::types::CaRole::Node)
            .unwrap();
        super::super::cert::verify_signature(&cert.certificate_der, &node_ca.certificate_der)
            .unwrap();
    }

    #[test]
    fn initialize_cluster_generates_age_keypair() {
        let result = initialize_cluster("test", "node-01").unwrap();

        let scopes: Vec<&AgeKeyScope> = result
            .security_state
            .age_keypairs
            .iter()
            .map(|keypair| &keypair.scope)
            .collect();
        assert_eq!(
            scopes,
            [
                &AgeKeyScope::ClusterWide,
                &AgeKeyScope::Namespace("default".into())
            ]
        );
        assert_eq!(
            result.age_public_key,
            result
                .security_state
                .namespace_age_keypair("default")
                .unwrap()
                .public_key,
            "the key init reports is the default namespace's, not the cluster's"
        );
    }

    #[test]
    fn format_init_output_contains_key_info() {
        let result = initialize_cluster("prod", "node-01").unwrap();
        let output = format_init_output(&result, Path::new("/media/usb/prod-root.age"));

        assert!(output.contains("Cluster initialised."));
        assert!(output.contains("prod"));
        // Init no longer mints a bootstrap token (M4); it points the operator
        // at the bound-token mint command instead.
        assert!(!output.contains("rbrg_join_1_"));
        assert!(output.contains("join-token create --node-id"));
        assert!(output.contains("/media/usb/prod-root.age"));
        assert!(output.contains("OIDC key ID:"));
    }

    #[test]
    fn initialize_cluster_generates_oidc_keypair() {
        let result = initialize_cluster("oidc-test", "node-01").unwrap();

        let oidc = result.security_state.oidc_signing_config.as_ref();
        assert!(oidc.is_some(), "OIDC signing config should be present");
        let oidc = oidc.unwrap();
        assert!(!oidc.key_id.is_empty());
        assert_eq!(oidc.key_id.len(), 16); // 8 bytes = 16 hex chars
        assert!(oidc.issuer.contains("oidc-test"));
        assert_eq!(oidc.public_key_der.len(), 32); // Ed25519 public key
        assert_eq!(result.oidc_key_id, oidc.key_id);
    }

    #[test]
    fn initialize_cluster_returns_nonzero_master_secret() {
        let result = initialize_cluster("secret-test", "node-01").unwrap();

        assert_ne!(result.master_secret, [0u8; 32]);
        assert_eq!(result.master_secret.len(), 32);
    }
}
