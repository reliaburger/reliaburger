//! Secret encryption using age.
//!
//! Handles `ENC[AGE:...]` encrypted environment variables. Each cluster
//! has a cluster-wide age keypair, and namespaces can optionally have
//! their own keypair for isolation.

use std::io::{Read as _, Write as _};

use age::secrecy::ExposeSecret;
use base64::Engine as _;

use super::crypto;
use super::types::{AgeKeyScope, AgeKeypair, SecurityState};

/// Errors from secret operations.
#[derive(Debug, thiserror::Error)]
pub enum SecretError {
    #[error("failed to generate age keypair: {0}")]
    KeyGenFailed(String),
    #[error("failed to encrypt secret: {0}")]
    EncryptFailed(String),
    #[error("failed to decrypt secret: {0}")]
    DecryptFailed(String),
    #[error("invalid ENC[AGE:...] format: {0}")]
    InvalidFormat(String),
    #[error("crypto error: {0}")]
    Crypto(crypto::CryptoError),
}

crate::error_chain::cause_from!(SecretError::Crypto(crypto::CryptoError),);

const ENC_PREFIX: &str = "ENC[AGE:";
const ENC_SUFFIX: &str = "]";

/// Generate a new age keypair for secret encryption.
///
/// The private key is wrapped with the provided IKM. Returns the
/// keypair struct for storage in Raft.
pub fn generate_age_keypair(
    scope: AgeKeyScope,
    wrapping_ikm: &[u8],
    generation: u64,
) -> Result<(AgeKeypair, age::x25519::Identity), SecretError> {
    let identity = crate::sesame::age_classic::generate_identity();
    let public_key = identity.to_public().to_string();
    let private_key_str = identity.to_string();

    let wrap_info = age_wrap_info(&scope);

    let wrapped = crypto::wrap_key(
        wrapping_ikm,
        private_key_str.expose_secret().as_bytes(),
        &wrap_info,
    )?;

    Ok((
        AgeKeypair {
            scope,
            public_key,
            private_key_wrapped: wrapped,
            generation,
            read_only: false,
        },
        identity,
    ))
}

/// The HKDF info an age private key of `scope` is wrapped for.
fn age_wrap_info(scope: &AgeKeyScope) -> String {
    match scope {
        AgeKeyScope::ClusterWide => "reliaburger-age-cluster-wrap-v1".to_string(),
        AgeKeyScope::Namespace(ns) => format!("reliaburger-age-ns-{ns}-wrap-v1"),
    }
}

/// Unwrap an age private key from Raft storage.
pub fn unwrap_age_identity(
    keypair: &AgeKeypair,
    wrapping_ikm: &[u8],
) -> Result<age::x25519::Identity, SecretError> {
    let private_key_bytes = crypto::unwrap_key(
        wrapping_ikm,
        &keypair.private_key_wrapped,
        &age_wrap_info(&keypair.scope),
    )?;
    let private_key_str = String::from_utf8(private_key_bytes)
        .map_err(|e| SecretError::DecryptFailed(format!("invalid UTF-8 in age key: {e}")))?;
    let identity: age::x25519::Identity = private_key_str
        .parse()
        .map_err(|e| SecretError::DecryptFailed(format!("invalid age identity: {e}")))?;
    Ok(identity)
}

/// Encrypt a plaintext secret with an age public key.
///
/// Returns the encrypted value in `ENC[AGE:...]` format, suitable
/// for embedding in app config files.
pub fn encrypt_secret(plaintext: &str, public_key: &str) -> Result<String, SecretError> {
    let recipient = super::age_classic::parse_recipient(public_key)
        .map_err(|e| SecretError::EncryptFailed(format!("invalid public key: {e}")))?;

    let encryptor =
        age::Encryptor::with_recipients(std::iter::once(&recipient as &dyn age::Recipient))
            .map_err(|e| SecretError::EncryptFailed(e.to_string()))?;

    let mut encrypted = vec![];
    let mut writer = encryptor
        .wrap_output(
            age::armor::ArmoredWriter::wrap_output(&mut encrypted, age::armor::Format::AsciiArmor)
                .map_err(|e| SecretError::EncryptFailed(e.to_string()))?,
        )
        .map_err(|e| SecretError::EncryptFailed(e.to_string()))?;

    writer
        .write_all(plaintext.as_bytes())
        .map_err(|e| SecretError::EncryptFailed(e.to_string()))?;
    let armored_writer = writer
        .finish()
        .map_err(|e| SecretError::EncryptFailed(e.to_string()))?;
    armored_writer
        .finish()
        .map_err(|e| SecretError::EncryptFailed(e.to_string()))?;

    let armored =
        String::from_utf8(encrypted).map_err(|e| SecretError::EncryptFailed(e.to_string()))?;

    // Encode as base64 for single-line embedding
    let encoded = base64::engine::general_purpose::STANDARD.encode(armored.as_bytes());

    Ok(format!("{ENC_PREFIX}{encoded}{ENC_SUFFIX}"))
}

/// Decrypt an `ENC[AGE:...]` value using an age identity (private key).
pub fn decrypt_secret(
    encrypted_value: &str,
    identity: &age::x25519::Identity,
) -> Result<String, SecretError> {
    let inner = parse_enc_age(encrypted_value)?;

    // Decode base64 → armored age
    let armored_bytes = base64::engine::general_purpose::STANDARD
        .decode(inner)
        .map_err(|e| SecretError::InvalidFormat(format!("invalid base64: {e}")))?;

    let decryptor = age::Decryptor::new(age::armor::ArmoredReader::new(&armored_bytes[..]))
        .map_err(|e| SecretError::DecryptFailed(e.to_string()))?;
    if decryptor.is_scrypt() {
        return Err(SecretError::DecryptFailed(
            "expected recipients-based encryption".to_string(),
        ));
    }

    let mut reader = decryptor
        .decrypt(std::iter::once(identity as &dyn age::Identity))
        .map_err(|e| SecretError::DecryptFailed(e.to_string()))?;

    let mut plaintext = String::new();
    reader
        .read_to_string(&mut plaintext)
        .map_err(|e| SecretError::DecryptFailed(e.to_string()))?;

    Ok(plaintext)
}

/// Extract the inner content from an `ENC[AGE:...]` string.
fn parse_enc_age(s: &str) -> Result<&str, SecretError> {
    let rest = s
        .strip_prefix(ENC_PREFIX)
        .ok_or_else(|| SecretError::InvalidFormat(format!("missing {ENC_PREFIX} prefix")))?;
    let inner = rest
        .strip_suffix(ENC_SUFFIX)
        .ok_or_else(|| SecretError::InvalidFormat(format!("missing {ENC_SUFFIX} suffix")))?;
    Ok(inner)
}

/// Check if a string is an `ENC[AGE:...]` encrypted value.
pub fn is_encrypted(s: &str) -> bool {
    s.starts_with(ENC_PREFIX) && s.ends_with(ENC_SUFFIX)
}

/// Every age identity that may decrypt a value stored in `namespace`,
/// newest generation first.
///
/// These are the namespace's own identities only, never the cluster-wide
/// ones (see [`SecurityState::decryption_keypairs`]). A key that won't
/// unwrap with `wrapping_ikm` is left out, so the caller fails closed on
/// the value it can't open rather than on the whole set.
pub fn namespace_identities(
    state: &SecurityState,
    namespace: &str,
    wrapping_ikm: &[u8],
) -> Vec<age::x25519::Identity> {
    state
        .decryption_keypairs(namespace)
        .into_iter()
        .filter_map(|kp| unwrap_age_identity(kp, wrapping_ikm).ok())
        .collect()
}

/// What a node holds to open `namespace`'s values with.
pub enum NamespaceKeys {
    /// No key for the namespace in this node's security state. A namespace
    /// has its key from the entry that first names it, so the key exists
    /// and hasn't reached this node: its replica, or the leader's view it
    /// reads, trails that entry.
    Missing,
    /// Keys are here, and none unwraps with this node's wrapping key.
    /// Waiting doesn't change that.
    Unwrappable,
    /// The identities to try, newest generation first.
    Identities(Vec<age::x25519::Identity>),
}

/// [`namespace_identities`], telling a namespace with no key here apart
/// from one whose keys this node can't unwrap.
pub fn namespace_keys(
    state: &SecurityState,
    namespace: &str,
    wrapping_ikm: &[u8],
) -> NamespaceKeys {
    if state.decryption_keypairs(namespace).is_empty() {
        return NamespaceKeys::Missing;
    }
    let identities = namespace_identities(state, namespace, wrapping_ikm);
    if identities.is_empty() {
        NamespaceKeys::Unwrappable
    } else {
        NamespaceKeys::Identities(identities)
    }
}

/// What a refusal says when `namespace`'s key isn't on this node. The
/// caller adds how long it waited and whether anything tries again.
pub fn key_not_here(namespace: &str) -> String {
    format!("namespace {namespace}'s secret key hasn't reached this node")
}

/// What a refusal says when `namespace`'s key is on this node and this
/// node's master key doesn't unwrap it.
pub fn key_does_not_unwrap(namespace: &str) -> String {
    format!(
        "namespace {namespace}'s secret key is on this node but doesn't open with this node's \
         master key ([security] master_key_path)"
    )
}

/// Why an encrypted value didn't open in `namespace`, and what to do: the
/// same words wherever a workload is refused for it.
///
/// Age ciphertext doesn't say who it was sealed for, and nothing tries the
/// cluster's key to find out, so this names every cause it could be.
pub fn not_sealed_for(namespace: &str) -> String {
    format!(
        "it isn't sealed for namespace {namespace}'s key (a value sealed for the cluster's key \
         or another namespace's doesn't open here); seal it again with the key from \
         `relish secret pubkey --namespace {namespace}`"
    )
}

/// Seal data with an age public key (used for sealing the root CA backup).
pub fn seal_with_age(data: &[u8], public_key: &str) -> Result<Vec<u8>, SecretError> {
    let recipient = super::age_classic::parse_recipient(public_key)
        .map_err(|e| SecretError::EncryptFailed(format!("invalid public key: {e}")))?;

    let encryptor =
        age::Encryptor::with_recipients(std::iter::once(&recipient as &dyn age::Recipient))
            .map_err(|e| SecretError::EncryptFailed(e.to_string()))?;

    let mut output = vec![];
    let mut writer = encryptor
        .wrap_output(&mut output)
        .map_err(|e| SecretError::EncryptFailed(e.to_string()))?;
    writer
        .write_all(data)
        .map_err(|e| SecretError::EncryptFailed(e.to_string()))?;
    writer
        .finish()
        .map_err(|e| SecretError::EncryptFailed(e.to_string()))?;

    Ok(output)
}

/// Unseal bytes encrypted with [`seal_with_age`].
/// This cryptographic primitive does not restore a cluster CA or validate its
/// state. A supported operator recovery workflow remains separate work.
pub fn unseal_with_age(
    sealed: &[u8],
    identity: &age::x25519::Identity,
) -> Result<Vec<u8>, SecretError> {
    let decryptor =
        age::Decryptor::new(sealed).map_err(|e| SecretError::DecryptFailed(e.to_string()))?;
    if decryptor.is_scrypt() {
        return Err(SecretError::DecryptFailed(
            "expected recipients-based encryption".to_string(),
        ));
    }

    let mut reader = decryptor
        .decrypt(std::iter::once(identity as &dyn age::Identity))
        .map_err(|e| SecretError::DecryptFailed(e.to_string()))?;

    let mut output = vec![];
    reader
        .read_to_end(&mut output)
        .map_err(|e| SecretError::DecryptFailed(e.to_string()))?;

    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_keypair() -> (age::x25519::Identity, String) {
        let id = crate::sesame::age_classic::generate_identity();
        let pk = id.to_public().to_string();
        (id, pk)
    }

    #[test]
    fn encrypt_decrypt_round_trip() {
        let (identity, public_key) = test_keypair();
        let plaintext = "database-password-123";

        let encrypted = encrypt_secret(plaintext, &public_key).unwrap();
        assert!(encrypted.starts_with(ENC_PREFIX));
        assert!(encrypted.ends_with(ENC_SUFFIX));

        let decrypted = decrypt_secret(&encrypted, &identity).unwrap();
        assert_eq!(decrypted, plaintext);
    }

    #[test]
    fn enc_age_format_parsing() {
        assert!(is_encrypted("ENC[AGE:abc123]"));
        assert!(!is_encrypted("plain-value"));
        assert!(!is_encrypted("ENC[AGE:no-closing-bracket"));
    }

    #[test]
    fn wrong_key_fails_decryption() {
        let (_identity1, public_key1) = test_keypair();
        let (identity2, _public_key2) = test_keypair();

        let encrypted = encrypt_secret("secret", &public_key1).unwrap();
        let result = decrypt_secret(&encrypted, &identity2);
        assert!(result.is_err());
    }

    #[test]
    fn generate_and_unwrap_age_keypair() {
        let wrapping_ikm = b"test-wrapping-material";
        let (keypair, identity) =
            generate_age_keypair(AgeKeyScope::ClusterWide, wrapping_ikm, 0).unwrap();

        assert!(!keypair.public_key.is_empty());
        assert_eq!(keypair.scope, AgeKeyScope::ClusterWide);
        assert_eq!(keypair.generation, 0);

        // Unwrap and compare
        let unwrapped = unwrap_age_identity(&keypair, wrapping_ikm).unwrap();
        assert_eq!(
            unwrapped.to_public().to_string(),
            identity.to_public().to_string()
        );
    }

    #[test]
    fn namespace_scoped_key_isolation() {
        let wrapping_ikm = b"test-wrapping-material";
        let (_kp_a, id_a) = generate_age_keypair(
            AgeKeyScope::Namespace("team-a".to_string()),
            wrapping_ikm,
            0,
        )
        .unwrap();
        let (_kp_b, id_b) = generate_age_keypair(
            AgeKeyScope::Namespace("team-b".to_string()),
            wrapping_ikm,
            0,
        )
        .unwrap();

        let pk_a = id_a.to_public().to_string();

        // Encrypt with team-a's key
        let encrypted = encrypt_secret("team-a-secret", &pk_a).unwrap();

        // Team A can decrypt
        let decrypted = decrypt_secret(&encrypted, &id_a).unwrap();
        assert_eq!(decrypted, "team-a-secret");

        // Team B cannot
        let result = decrypt_secret(&encrypted, &id_b);
        assert!(result.is_err());
    }

    #[test]
    fn seal_unseal_round_trip() {
        let (identity, public_key) = test_keypair();
        let data = b"root-ca-private-key-bytes";

        let sealed = seal_with_age(data, &public_key).unwrap();
        assert_ne!(sealed, data);

        let unsealed = unseal_with_age(&sealed, &identity).unwrap();
        assert_eq!(unsealed, data);
    }

    #[test]
    fn namespace_identities_follow_the_namespaces_own_keys() {
        let ikm = b"test-wrapping-material";
        let (cluster, _) = generate_age_keypair(AgeKeyScope::ClusterWide, ikm, 0).unwrap();
        let (team_a, team_a_id) =
            generate_age_keypair(AgeKeyScope::Namespace("team-a".into()), ikm, 0).unwrap();
        let state = SecurityState {
            age_keypairs: vec![cluster.clone(), team_a],
            ..SecurityState::default()
        };
        let cluster_sealed = encrypt_secret("shared", &cluster.public_key).unwrap();

        let team_a_ids = namespace_identities(&state, "team-a", ikm);
        assert_eq!(team_a_ids.len(), 1);
        assert_eq!(
            team_a_ids[0].to_public().to_string(),
            team_a_id.to_public().to_string()
        );
        assert!(decrypt_secret(&cluster_sealed, &team_a_ids[0]).is_err());

        assert!(
            namespace_identities(&state, "team-b", ikm).is_empty(),
            "team-b has no key, and the cluster's is no substitute"
        );
    }

    #[test]
    fn a_key_that_does_not_unwrap_is_told_apart_from_one_that_is_missing() {
        let ikm = b"test-wrapping-material";
        let (team_a, _) =
            generate_age_keypair(AgeKeyScope::Namespace("team-a".into()), ikm, 0).unwrap();
        let state = SecurityState {
            age_keypairs: vec![team_a],
            ..SecurityState::default()
        };

        assert!(matches!(
            namespace_keys(&state, "team-a", ikm),
            NamespaceKeys::Identities(identities) if identities.len() == 1
        ));
        assert!(matches!(
            namespace_keys(&state, "team-a", b"another-clusters-material"),
            NamespaceKeys::Unwrappable
        ));
        assert!(matches!(
            namespace_keys(&state, "team-b", ikm),
            NamespaceKeys::Missing
        ));
        assert!(key_does_not_unwrap("team-a").contains("master_key_path"));
        assert!(!key_not_here("team-b").contains("retried"));
    }

    /// PKI8: a secret sealed under generation N must still decrypt after a
    /// rotation adds generation N+1 and retires N. The agent decrypts by
    /// trying every live identity newest-first, so both the old and the new
    /// secret open; a node that only holds the new key cannot read the old
    /// secret — which is why finalize must wait until every workload has
    /// re-sealed.
    #[test]
    fn secrets_decrypt_under_any_live_generation() {
        fn try_all(encrypted: &str, identities: &[age::x25519::Identity]) -> Option<String> {
            identities
                .iter()
                .find_map(|id| decrypt_secret(encrypted, id).ok())
        }

        let ikm = b"test-wrapping-material";
        let (kp0, id0) = generate_age_keypair(AgeKeyScope::ClusterWide, ikm, 0).unwrap();
        let (kp1, id1) = generate_age_keypair(AgeKeyScope::ClusterWide, ikm, 1).unwrap();

        // A secret sealed before the rotation, and one sealed after.
        let old_secret = encrypt_secret("db-password", &kp0.public_key).unwrap();
        let new_secret = encrypt_secret("api-key", &kp1.public_key).unwrap();

        // The agent holds both generations, newest first.
        let live = [id1, id0];
        assert_eq!(try_all(&old_secret, &live).as_deref(), Some("db-password"));
        assert_eq!(try_all(&new_secret, &live).as_deref(), Some("api-key"));

        // Holding only the new key can't open the pre-rotation secret — the
        // data loss PKI8 guards against.
        assert!(try_all(&old_secret, &live[..1]).is_none());
    }

    // Values sealed by an age 0.10 build (Reliaburger 0.2.1 and earlier),
    // checked in as fixtures. App configs carry `ENC[AGE:...]` values for
    // years, so later age releases have to keep opening them (#1026).
    const AGE_0_10_IDENTITY: &str = include_str!("../../tests/fixtures/age/identity.txt");

    fn fixture_identity() -> age::x25519::Identity {
        AGE_0_10_IDENTITY.trim().parse().unwrap()
    }

    #[test]
    fn an_env_secret_sealed_by_age_0_10_still_decrypts() {
        let sealed = include_str!("../../tests/fixtures/age/secret-env.txt").trim();
        assert!(is_encrypted(sealed));
        assert_eq!(
            decrypt_secret(sealed, &fixture_identity()).unwrap(),
            "fixture-secret-value"
        );
    }

    /// `ENC[AGE:...]` wraps the armored age text in standard, padded
    /// base64. age's own output is random, so pin the engine directly with
    /// strings computed by Python's `base64`: a base64 release that changed
    /// the alphabet or the padding would fail here rather than change every
    /// value we seal (#1026).
    #[test]
    fn enc_base64_matches_the_rfc_4648_known_answers() {
        let engine = base64::engine::general_purpose::STANDARD;
        let cases: [(&[u8], &str); 6] = [
            (b"", ""),
            (b"f", "Zg=="),
            (b"fo", "Zm8="),
            (b"foo", "Zm9v"),
            (&[0xfb, 0xff, 0xbf], "+/+/"),
            (&[0, 1, 2, 3, 4], "AAECAwQ="),
        ];
        for (bytes, encoded) in cases {
            assert_eq!(engine.encode(bytes), encoded);
            assert_eq!(engine.decode(encoded).unwrap(), bytes);
        }
    }

    #[test]
    fn an_enc_value_without_canonical_padding_is_refused() {
        let (identity, _) = test_keypair();
        for inner in ["Zg", "Zh==", "-_-_"] {
            let value = format!("{ENC_PREFIX}{inner}{ENC_SUFFIX}");
            assert!(
                matches!(
                    decrypt_secret(&value, &identity),
                    Err(SecretError::InvalidFormat(_))
                ),
                "{inner}"
            );
        }
    }

    #[test]
    fn a_root_key_sealed_by_age_0_10_still_unseals() {
        let sealed = include_bytes!("../../tests/fixtures/age/sealed-root-key.age");
        assert_eq!(
            unseal_with_age(sealed, &fixture_identity()).unwrap(),
            b"fixture sealed bytes"
        );
    }

    // Values sealed by an age 0.11.5 build (Reliaburger 0.2.3 to 0.3.x),
    // checked in before the move to age 0.13 (#2568). The key file is in
    // `relish secret keygen`'s format.
    fn age_0_11_identity() -> age::x25519::Identity {
        include_str!("../../tests/fixtures/age/0.11/operator-key.txt")
            .lines()
            .find(|line| line.starts_with("AGE-SECRET-KEY-1"))
            .unwrap()
            .parse()
            .unwrap()
    }

    #[test]
    fn an_env_secret_sealed_by_age_0_11_still_decrypts() {
        let sealed = include_str!("../../tests/fixtures/age/0.11/secret-env.txt").trim();
        assert!(is_encrypted(sealed));
        assert_eq!(
            decrypt_secret(sealed, &age_0_11_identity()).unwrap(),
            "fixture-secret-value"
        );
    }

    #[test]
    fn a_root_key_sealed_by_age_0_11_still_unseals() {
        let sealed = include_bytes!("../../tests/fixtures/age/0.11/sealed-root-key.age");
        assert_eq!(
            unseal_with_age(sealed, &age_0_11_identity()).unwrap(),
            b"fixture sealed bytes"
        );
    }

    /// What we seal today must stay plain age v1 with one X25519 stanza,
    /// which every age release since 0.10 opens, so a node or operator
    /// tool on an older build can still read it. age 0.13 deprecates X25519
    /// in favour of post-quantum recipients (`age1pq1...`), which older
    /// releases can't open; moving to them is a format change (#2568).
    #[test]
    fn new_seals_use_the_age_v1_x25519_stanza_older_releases_read() {
        let (identity, public_key) = test_keypair();
        let sealed = seal_with_age(b"bytes", &public_key).unwrap();
        let header = String::from_utf8_lossy(&sealed).into_owned();
        let mut lines = header.lines();
        assert_eq!(lines.next(), Some("age-encryption.org/v1"));
        // age adds a random "grease" stanza now and then, which every
        // reader skips; the rest must be the one X25519 stanza.
        let stanzas: Vec<&str> = lines
            .take_while(|line| !line.starts_with("---"))
            .filter_map(|line| line.strip_prefix("-> "))
            .filter_map(|stanza| stanza.split(' ').next())
            .filter(|tag| !tag.ends_with("-grease"))
            .collect();
        assert_eq!(stanzas, ["X25519"], "{header}");
        assert_eq!(unseal_with_age(&sealed, &identity).unwrap(), b"bytes");

        let value = encrypt_secret("value", &public_key).unwrap();
        let armored = base64::engine::general_purpose::STANDARD
            .decode(parse_enc_age(&value).unwrap())
            .unwrap();
        assert!(armored.starts_with(b"-----BEGIN AGE ENCRYPTED FILE-----\n"));
        assert_eq!(decrypt_secret(&value, &identity).unwrap(), "value");
    }
}
