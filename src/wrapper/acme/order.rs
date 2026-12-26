//! One ACME order for one host, from new order to certificate (#1667).
//!
//! The steps are RFC 8555's: place the order, answer each pending
//! authorisation's HTTP-01 challenge, tell the CA it's ready, finalise with
//! a CSR, and download the chain. Answering a challenge is the caller's
//! business, through a [`ChallengePublisher`]: the leader writes it into
//! council state and waits until the nodes have applied it, since the CA
//! may knock on any of them.

use std::time::Duration;

use instant_acme::{
    AuthorizationStatus, ChallengeType, Identifier, NewOrder, OrderStatus, RetryPolicy,
};

use super::client::AcmeClientError;

/// How long the CA gets to validate the challenges once told they're ready.
const VALIDATION_TIMEOUT: Duration = Duration::from_secs(90);

/// How long the CA gets to issue once the CSR is in.
const ISSUANCE_TIMEOUT: Duration = Duration::from_secs(90);

/// Where the caller puts a challenge so the CA can fetch it.
pub trait ChallengePublisher {
    /// Make `key_authorization` answerable at
    /// `http://<host>/.well-known/acme-challenge/<token>` on every node, and
    /// return once it is.
    fn publish(
        &mut self,
        host: &str,
        token: &str,
        key_authorization: &str,
    ) -> impl std::future::Future<Output = Result<(), String>> + Send;

    /// Stop answering `token`. Called for every published token, whether
    /// the order worked or not.
    fn withdraw(&mut self, token: &str) -> impl std::future::Future<Output = ()> + Send;

    /// Whether this node still leads. Asked before the CA is told to
    /// validate and before the CSR goes in, so a deposed leader stops
    /// mid-order instead of buying a certificate it can't store.
    fn still_leads(&mut self) -> impl std::future::Future<Output = bool> + Send;
}

/// Whether a refused `newOrder` that named the certificate it replaces is
/// worth placing again without `replaces` (RFC 9773 §5). The CA answers
/// `alreadyReplaced` when an earlier order, from a leader that died
/// mid-renewal say, already named it, and a malformed-request problem when
/// it doesn't like the identifier. Without the retry, every renewal would
/// fail until that order expired, or for good.
pub fn retry_without_replaces(error: &instant_acme::Error) -> bool {
    match error {
        instant_acme::Error::Unsupported(_) => true,
        instant_acme::Error::Api(problem) => {
            let kind = problem.r#type.as_deref().unwrap_or_default();
            let detail = problem.detail.as_deref().unwrap_or_default();
            kind.ends_with(":alreadyReplaced")
                || detail.to_ascii_lowercase().contains("replace")
                || kind.ends_with(":malformed")
        }
        _ => false,
    }
}

/// A certificate the CA issued, with the key it certifies.
pub struct IssuedCertificate {
    /// The chain, leaf first, as PEM.
    pub chain_pem: String,
    /// The leaf's private key, PKCS#8 DER. Seal it before it goes anywhere;
    /// it's wiped from memory when dropped.
    pub key_pkcs8_der: zeroize::Zeroizing<Vec<u8>>,
    /// The leaf's validity, in Unix seconds.
    pub not_before_unix: i64,
    /// The leaf's expiry, in Unix seconds.
    pub not_after_unix: i64,
}

// Hand-written so the key never reaches a log through `{:?}`.
impl std::fmt::Debug for IssuedCertificate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IssuedCertificate")
            .field("not_before_unix", &self.not_before_unix)
            .field("not_after_unix", &self.not_after_unix)
            .finish_non_exhaustive()
    }
}

/// Order, validate and download a certificate for `host`.
///
/// Every challenge published is withdrawn before this returns, whatever
/// happened.
///
/// `replaces` is the PEM chain of the certificate this order renews. When
/// the CA offers renewal information, the order names it (RFC 9773 §5), so
/// the CA can tell a renewal from a new certificate for its rate limits.
pub async fn order_certificate(
    account: &instant_acme::Account,
    host: &str,
    replaces: Option<&str>,
    publisher: &mut impl ChallengePublisher,
) -> Result<IssuedCertificate, AcmeClientError> {
    let mut published = Vec::new();
    let result = run_order(account, host, replaces, publisher, &mut published).await;
    for token in &published {
        publisher.withdraw(token).await;
    }
    result
}

async fn run_order(
    account: &instant_acme::Account,
    host: &str,
    replaces: Option<&str>,
    publisher: &mut impl ChallengePublisher,
    published: &mut Vec<String>,
) -> Result<IssuedCertificate, AcmeClientError> {
    let identifiers = [Identifier::Dns(host.to_string())];
    let leaf = replaces.and_then(leaf_der);
    let replaced = leaf.as_ref().and_then(|leaf| {
        instant_acme::CertificateIdentifier::try_from(leaf)
            .ok()
            .map(|identifier| identifier.into_owned())
    });
    let named = replaced.is_some();
    let new_order = match replaced {
        Some(identifier) => NewOrder::new(&identifiers).replaces(identifier),
        None => NewOrder::new(&identifiers),
    };
    let mut order = match account.new_order(&new_order).await {
        // A CA without ARI, or one that already has an order replacing this
        // certificate: order plainly instead.
        Err(error) if named && retry_without_replaces(&error) => {
            account.new_order(&NewOrder::new(&identifiers)).await?
        }
        result => result?,
    };

    let mut authorizations = order.authorizations();
    while let Some(authorization) = authorizations.next().await {
        let mut authorization = authorization?;
        match authorization.status {
            // A CA may reuse a recent authorisation (Pebble does, half the
            // time): nothing to prove.
            AuthorizationStatus::Valid => continue,
            AuthorizationStatus::Pending => {}
            status => {
                return Err(AcmeClientError::Http(format!(
                    "the CA's authorisation for {host} is {status:?}"
                )));
            }
        }
        let mut challenge = authorization
            .challenge(ChallengeType::Http01)
            .ok_or_else(|| {
                AcmeClientError::Http(format!("the CA offered no HTTP-01 challenge for {host}"))
            })?;
        let token = challenge.token.clone();
        let key_authorization = challenge.key_authorization();
        // Recorded before publishing, so a publish that half-worked is
        // withdrawn too.
        published.push(token.clone());
        publisher
            .publish(host, &token, key_authorization.as_str())
            .await
            .map_err(AcmeClientError::Http)?;
        if !publisher.still_leads().await {
            return Err(AcmeClientError::Http(
                "this node stopped leading mid-order".to_string(),
            ));
        }
        challenge.set_ready().await?;
    }

    let status = order
        .poll_ready(&RetryPolicy::new().timeout(VALIDATION_TIMEOUT))
        .await?;
    if status != OrderStatus::Ready {
        return Err(AcmeClientError::Http(format!(
            "the CA could not validate {host}: the order is {status:?}{}",
            order
                .state()
                .error
                .as_ref()
                .map(|problem| format!(" ({problem})"))
                .unwrap_or_default()
        )));
    }

    let key =
        rcgen::KeyPair::generate().map_err(|error| AcmeClientError::Seal(error.to_string()))?;
    let mut params = rcgen::CertificateParams::new(vec![host.to_string()])
        .map_err(|error| AcmeClientError::Http(error.to_string()))?;
    params.distinguished_name = rcgen::DistinguishedName::new();
    let csr = params
        .serialize_request(&key)
        .map_err(|error| AcmeClientError::Http(error.to_string()))?;
    if !publisher.still_leads().await {
        return Err(AcmeClientError::Http(
            "this node stopped leading mid-order".to_string(),
        ));
    }
    order.finalize_csr(csr.der()).await?;
    let chain_pem = order
        .poll_certificate(&RetryPolicy::new().timeout(ISSUANCE_TIMEOUT))
        .await?;

    let (not_before_unix, not_after_unix) = leaf_validity(&chain_pem)?;
    Ok(IssuedCertificate {
        chain_pem,
        key_pkcs8_der: zeroize::Zeroizing::new(key.serialize_der()),
        not_before_unix,
        not_after_unix,
    })
}

/// The first certificate in a PEM chain, as DER.
fn leaf_der(chain_pem: &str) -> Option<rustls::pki_types::CertificateDer<'static>> {
    super::state::parse_pem_certificates(chain_pem)
        .ok()?
        .into_iter()
        .next()
        .map(rustls::pki_types::CertificateDer::from)
}

/// What the CA's renewal information (RFC 9773) says about the leaf in
/// `chain_pem`: its suggested window, and how long until it's worth asking
/// again. `None` when the CA offers no ARI.
pub async fn renewal_window(
    account: &instant_acme::Account,
    chain_pem: &str,
) -> Result<Option<(super::state::RenewalWindow, Duration)>, AcmeClientError> {
    let leaf = leaf_der(chain_pem)
        .ok_or_else(|| AcmeClientError::Http("the stored chain is empty".to_string()))?;
    let identifier = instant_acme::CertificateIdentifier::try_from(&leaf)
        .map_err(|error| AcmeClientError::Http(format!("the stored leaf: {error}")))?;
    match account.renewal_info(&identifier).await {
        Ok((info, retry)) => Ok(Some((
            super::state::RenewalWindow {
                start_unix: info.suggested_window.start.unix_timestamp(),
                end_unix: info.suggested_window.end.unix_timestamp(),
            },
            retry,
        ))),
        Err(instant_acme::Error::Unsupported(_)) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// The first certificate's validity in a PEM chain, in Unix seconds.
pub fn leaf_validity(chain_pem: &str) -> Result<(i64, i64), AcmeClientError> {
    use x509_parser::prelude::FromDer;
    let chain = super::state::parse_pem_certificates(chain_pem).map_err(AcmeClientError::Http)?;
    let leaf = chain
        .first()
        .ok_or_else(|| AcmeClientError::Http("the CA sent an empty chain".to_string()))?;
    let (_, parsed) = x509_parser::certificate::X509Certificate::from_der(leaf)
        .map_err(|error| AcmeClientError::Http(format!("the CA sent a bad leaf: {error}")))?;
    Ok((
        parsed.validity().not_before.timestamp(),
        parsed.validity().not_after.timestamp(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_leaf_validity_is_read_from_the_first_certificate() {
        let mut params =
            rcgen::CertificateParams::new(vec!["shop.example.com".to_string()]).unwrap();
        params.not_before = time::OffsetDateTime::from_unix_timestamp(1_000_000).unwrap();
        params.not_after = time::OffsetDateTime::from_unix_timestamp(2_000_000).unwrap();
        let key = rcgen::KeyPair::generate().unwrap();
        let leaf = params.self_signed(&key).unwrap();
        let other = rcgen::generate_simple_self_signed(vec!["ca.example.com".to_string()]).unwrap();
        let chain = format!("{}{}", leaf.pem(), other.cert.pem());
        assert_eq!(leaf_validity(&chain).unwrap(), (1_000_000, 2_000_000));
        assert!(leaf_validity("").is_err());
    }

    fn problem(kind: &str, detail: &str) -> instant_acme::Error {
        instant_acme::Error::Api(
            serde_json::from_value(serde_json::json!({ "type": kind, "detail": detail })).unwrap(),
        )
    }

    /// Review H1: a renewal the CA refuses because an earlier order already
    /// replaces the certificate is retried without `replaces`.
    #[test]
    fn a_refused_replacement_is_ordered_again_plainly() {
        assert!(retry_without_replaces(&problem(
            "urn:ietf:params:acme:error:alreadyReplaced",
            "certificate already replaced"
        )));
        assert!(retry_without_replaces(&problem(
            "urn:ietf:params:acme:error:malformed",
            "replaces field mismatch"
        )));
        assert!(retry_without_replaces(&instant_acme::Error::Unsupported(
            "ACME renewal information (ARI)"
        )));
        assert!(!retry_without_replaces(&problem(
            "urn:ietf:params:acme:error:rateLimited",
            "too many new orders"
        )));
        assert!(!retry_without_replaces(&instant_acme::Error::Timeout(None)));
    }

    #[test]
    fn an_issued_certificate_never_prints_its_key() {
        let issued = IssuedCertificate {
            chain_pem: String::new(),
            key_pkcs8_der: zeroize::Zeroizing::new(b"secret key bytes".to_vec()),
            not_before_unix: 1,
            not_after_unix: 2,
        };
        let printed = format!("{issued:?}");
        assert!(!printed.contains("secret"), "{printed}");
        assert!(!printed.contains("115, 101, 99"), "{printed}");
    }
}
