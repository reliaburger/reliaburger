//! Serving the certificates the leader stored (#1667).
//!
//! Every node keeps the ACME certificates from its own replica ready for
//! the TLS listener: each one's key unsealed once, when council state
//! changes, never on the handshake path. The handshake looks a host up in a
//! map behind a `std::sync::RwLock`, the same shape as the routing table's
//! [`CertificateModes`](crate::wrapper::routing::CertificateModes).

use std::collections::HashMap;
use std::sync::Arc;

use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};

use super::state::{AcmeCertificate, AcmeState, CERTIFICATE_KEY_WRAP_INFO, parse_pem_certificates};

/// The ACME state a node's ingress reads, and the key that unseals its
/// certificates. Bun builds one from its council.
#[derive(Clone)]
pub struct IngressAcme {
    /// The ACME state this node's replica has applied.
    pub updates: tokio::sync::watch::Receiver<Arc<AcmeState>>,
    /// The cluster's wrapping key. `None` on a node without one: it answers
    /// challenges but can't serve ACME certificates.
    pub wrapping_key: Option<[u8; 32]>,
}

impl std::fmt::Debug for IngressAcme {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IngressAcme").finish_non_exhaustive()
    }
}

/// One host's certificate, ready to hand to rustls.
#[derive(Clone)]
struct Served {
    key: Arc<rustls::sign::CertifiedKey>,
    not_before_unix: i64,
    not_after_unix: i64,
}

/// The ACME certificates this node serves, by host.
pub struct AcmeCertificates {
    // `get` runs in rustls's synchronous resolver, so this is a std lock,
    // held only to clone an `Arc`.
    current: std::sync::RwLock<Arc<HashMap<String, Served>>>,
}

impl std::fmt::Debug for AcmeCertificates {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AcmeCertificates").finish_non_exhaustive()
    }
}

impl Default for AcmeCertificates {
    fn default() -> Self {
        Self {
            current: std::sync::RwLock::new(Arc::new(HashMap::new())),
        }
    }
}

impl AcmeCertificates {
    /// The certificate for `host` if one is stored and valid at `now_unix`.
    pub fn get(&self, host: &str, now_unix: i64) -> Option<Arc<rustls::sign::CertifiedKey>> {
        let current = Arc::clone(&self.current.read().unwrap_or_else(|p| p.into_inner()));
        let host = crate::wrapper::routing::normalise_host(host);
        current
            .get(&host)
            .filter(|served| served.not_before_unix <= now_unix && now_unix < served.not_after_unix)
            .map(|served| Arc::clone(&served.key))
    }

    /// Replace what's served with `state`'s certificates, unsealed with
    /// `wrapping_key`. A certificate that won't unseal or load is left out
    /// and named in the returned errors; the others still serve.
    pub fn load(&self, state: &AcmeState, wrapping_key: &[u8; 32]) -> Vec<String> {
        let (served, errors) = unseal_all(state, wrapping_key);
        self.publish(served);
        errors
    }

    fn publish(&self, served: HashMap<String, Served>) {
        *self.current.write().unwrap_or_else(|p| p.into_inner()) = Arc::new(served);
    }

    /// Keep this in step with `acme.updates` until `shutdown`. Runs beside
    /// the listeners, like the operator pair's reload loop. Certificates are
    /// unsealed only when the stored ones change, never per handshake.
    pub async fn follow(
        &self,
        mut acme: IngressAcme,
        shutdown: tokio_util::sync::CancellationToken,
    ) {
        let Some(wrapping_key) = acme.wrapping_key else {
            return;
        };
        let mut loaded: Option<std::collections::BTreeMap<String, AcmeCertificate>> = None;
        loop {
            // Copy the state out of the borrow in one statement.
            let state = Arc::clone(&acme.updates.borrow_and_update());
            if loaded.as_ref() != Some(&state.certificates) {
                let unsealing = Arc::clone(&state);
                // A few AES-GCM decryptions and key parses per host: off the
                // runtime, since a cluster may hold hundreds.
                let unsealed =
                    tokio::task::spawn_blocking(move || unseal_all(&unsealing, &wrapping_key))
                        .await;
                if let Ok((served, errors)) = unsealed {
                    self.publish(served);
                    for error in errors {
                        crate::diag!("wrapper: can't serve an ACME certificate: {error}");
                    }
                    loaded = Some(state.certificates.clone());
                }
            }
            tokio::select! {
                biased;
                _ = shutdown.cancelled() => return,
                changed = acme.updates.changed() => if changed.is_err() { return },
            }
        }
    }
}

/// Every stored certificate that unseals and loads, by host, and an error
/// line for each that doesn't.
fn unseal_all(
    state: &AcmeState,
    wrapping_key: &[u8; 32],
) -> (HashMap<String, Served>, Vec<String>) {
    let mut errors = Vec::new();
    let mut served = HashMap::new();
    for (host, certificate) in &state.certificates {
        match ready(host, certificate, wrapping_key) {
            Ok(ready) => {
                served.insert(host.clone(), ready);
            }
            Err(error) => errors.push(format!("{host}: {error}")),
        }
    }
    (served, errors)
}

/// Unseal and parse one stored certificate.
fn ready(
    host: &str,
    certificate: &AcmeCertificate,
    wrapping_key: &[u8; 32],
) -> Result<Served, String> {
    if certificate.sealed_key.hkdf_info != CERTIFICATE_KEY_WRAP_INFO {
        return Err("the key was not sealed as an ACME certificate key".to_string());
    }
    let key = crate::sesame::crypto::unwrap_key(
        wrapping_key,
        &certificate.sealed_key,
        CERTIFICATE_KEY_WRAP_INFO,
    )
    .map_err(|error| format!("unsealing the key: {error}"))?;
    let chain: Vec<CertificateDer<'static>> = parse_pem_certificates(&certificate.chain_pem)?
        .into_iter()
        .map(CertificateDer::from)
        .collect();
    let Some(leaf) = chain.first() else {
        return Err("the stored chain is empty".to_string());
    };
    // Never serve a certificate under a name it doesn't carry (review N6).
    if !leaf_names(leaf)?.iter().any(|name| name == host) {
        return Err(format!("the stored certificate doesn't name {host}"));
    }
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key));
    let key = crate::wrapper::tls::certified_key(chain, key).map_err(|error| error.to_string())?;
    Ok(Served {
        key,
        not_before_unix: certificate.not_before_unix,
        not_after_unix: certificate.not_after_unix,
    })
}

/// The DNS names in a leaf's subject alternative names, lower case.
fn leaf_names(leaf: &CertificateDer<'_>) -> Result<Vec<String>, String> {
    use x509_parser::prelude::{FromDer, GeneralName};
    let (_, parsed) = x509_parser::certificate::X509Certificate::from_der(leaf)
        .map_err(|error| format!("the stored leaf doesn't parse: {error}"))?;
    let names = parsed
        .subject_alternative_name()
        .map_err(|error| format!("the stored leaf's names don't parse: {error}"))?
        .map(|extension| {
            extension
                .value
                .general_names
                .iter()
                .filter_map(|name| match name {
                    GeneralName::DNSName(name) => Some(name.to_ascii_lowercase()),
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(names)
}

/// A stored certificate for `host`, valid from `not_before` to
/// `not_after`, its key sealed with `key`: a self-signed leaf.
#[cfg(test)]
pub(crate) fn stored_for_tests(
    host: &str,
    not_before: i64,
    not_after: i64,
    key: &[u8; 32],
) -> AcmeCertificate {
    let mut params = rcgen::CertificateParams::new(vec![host.to_string()]).unwrap();
    params.not_before = time::OffsetDateTime::from_unix_timestamp(not_before).unwrap();
    params.not_after = time::OffsetDateTime::from_unix_timestamp(not_after).unwrap();
    let leaf_key = rcgen::KeyPair::generate().unwrap();
    let leaf = params.self_signed(&leaf_key).unwrap();
    AcmeCertificate {
        chain_pem: leaf.pem(),
        sealed_key: crate::sesame::crypto::wrap_key(
            key,
            &leaf_key.serialize_der(),
            CERTIFICATE_KEY_WRAP_INFO,
        )
        .unwrap(),
        not_before_unix: not_before,
        not_after_unix: not_after,
        issued_at_unix: not_before,
        directory: "https://127.0.0.1:1/dir".to_string(),
        renewal_window: None,
        ari_next_check_unix: Some(0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wrapper::acme::state::AcmeChange;

    const KEY: [u8; 32] = [5; 32];

    fn stored(host: &str, not_before: i64, not_after: i64, key: &[u8; 32]) -> AcmeCertificate {
        stored_for_tests(host, not_before, not_after, key)
    }

    fn state_with(certificates: &[(&str, AcmeCertificate)]) -> AcmeState {
        let mut state = AcmeState::default();
        for (host, certificate) in certificates {
            state
                .apply(&AcmeChange::Certificate {
                    host: host.to_string(),
                    certificate: certificate.clone(),
                })
                .unwrap();
        }
        state
    }

    #[test]
    fn a_stored_certificate_is_served_only_inside_its_validity() {
        let served = AcmeCertificates::default();
        let state = state_with(&[(
            "shop.example.com",
            stored("shop.example.com", 1_000, 2_000, &KEY),
        )]);
        assert!(served.load(&state, &KEY).is_empty());
        assert!(served.get("shop.example.com", 1_500).is_some());
        assert!(served.get("Shop.Example.com:443", 1_500).is_some());
        assert!(served.get("shop.example.com", 999).is_none());
        assert!(served.get("shop.example.com", 2_000).is_none());
        assert!(served.get("other.example.com", 1_500).is_none());
    }

    #[test]
    fn a_certificate_that_wont_unseal_is_left_out_and_named() {
        let served = AcmeCertificates::default();
        let state = state_with(&[
            (
                "good.example.com",
                stored("good.example.com", 0, 4_000_000_000, &KEY),
            ),
            (
                "bad.example.com",
                stored("bad.example.com", 0, 4_000_000_000, &[6; 32]),
            ),
        ]);
        let errors = served.load(&state, &KEY);
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].starts_with("bad.example.com"), "{errors:?}");
        assert!(served.get("good.example.com", 10).is_some());
        assert!(served.get("bad.example.com", 10).is_none());
    }

    /// Review N6: a certificate stored under a host it doesn't name is
    /// never served for that host.
    #[test]
    fn a_certificate_for_another_name_is_left_out() {
        let served = AcmeCertificates::default();
        let state = state_with(&[(
            "shop.example.com",
            stored("other.example.com", 0, 4_000_000_000, &KEY),
        )]);
        let errors = served.load(&state, &KEY);
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].contains("doesn't name"), "{errors:?}");
        assert!(served.get("shop.example.com", 10).is_none());
    }

    #[tokio::test]
    async fn the_served_set_follows_council_state() {
        let served = Arc::new(AcmeCertificates::default());
        let (tx, rx) = tokio::sync::watch::channel(Arc::new(AcmeState::default()));
        let shutdown = tokio_util::sync::CancellationToken::new();
        let follower = {
            let served = Arc::clone(&served);
            let shutdown = shutdown.clone();
            tokio::spawn(async move {
                served
                    .follow(
                        IngressAcme {
                            updates: rx,
                            wrapping_key: Some(KEY),
                        },
                        shutdown,
                    )
                    .await
            })
        };
        tx.send_replace(Arc::new(state_with(&[(
            "shop.example.com",
            stored("shop.example.com", 0, 4_000_000_000, &KEY),
        )])));
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while served.get("shop.example.com", 10).is_none() {
            assert!(tokio::time::Instant::now() < deadline, "never served");
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        tx.send_replace(Arc::new(AcmeState::default()));
        while served.get("shop.example.com", 10).is_some() {
            assert!(tokio::time::Instant::now() < deadline, "never withdrawn");
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        shutdown.cancel();
        follower.await.unwrap();
    }
}
